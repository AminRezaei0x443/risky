//! Experimental multi-block compilation through Cranelift (`cranelift`
//! feature, x86-64 only).
//!
//! Three compilers turn guest code that the runtime has already recorded or
//! discovered into one Cranelift function each:
//!
//! - [`compile_trace`]: a single recorded loop path ([`RecordedTrace`]).
//!   Every branch and indirect jump is guarded to follow the recorded
//!   direction or target.
//! - [`compile_region`] and [`compile_region_with_memory_hoist`]: a cyclic
//!   subgraph with several paths ([`RecordedRegion`]).
//! - [`compile_aot_function`]: a whole guest function with several entry
//!   points ([`AotFunction`]).
//!
//! Guest registers live in Cranelift variables inside the function. Every
//! exit writes all of `x1`..`x31` back to `cpu.xregs`, adds the retired
//! instructions to `cpu.instret`, sets `cpu.pc`, and returns a code, so the
//! guest state is precise at each exit. Only the instructions accepted by
//! [`body_supported`] may appear in block bodies.
//!
//! # Entry ABI
//!
//! All three produce code entered at offset 0 as
//! `extern "C" fn(cpu: *mut Cpu64, mem: *mut ContigArena, budget: u64) -> u64`
//! (System V). Only [`ContigArena`](risky_memory::ContigArena) is supported.
//! Guest loads and stores are checked for alignment and against the arena's
//! `jit_load_*` and `jit_fast_*` windows and then access host memory
//! directly, so the
//! [crate-level safety obligations](crate#safety-obligations-for-running-compiled-code)
//! for `cpu` and `mem` apply. The returned [`CompiledBlock`] has no link
//! sites.
//!
//! The meaning of `budget` differs: for traces and regions it is the maximum
//! number of passes through the head block; for AOT functions it is an exact
//! instruction count. Return codes:
//!
//! | Code | Meaning | `cpu.pc` |
//! |------|---------|----------|
//! | [`STOP_NEXT_BLOCK`] | budget exhausted at the head (trace, region), or control left the function (AOT) | next guest PC |
//! | [`TRACE_EXIT_BRANCH`] | a branch left the recorded path or region | the branch successor taken |
//! | [`TRACE_EXIT_INDIRECT`] | an indirect jump target was not recorded | the computed target |
//! | [`STOP_UNSUPPORTED`] | an access missed the memory window or was misaligned, or (AOT) a [`AotTerm::RuntimeExit`] was reached | the instruction, not executed |
//! | [`STOP_FUEL`] | (AOT only) the remaining budget is smaller than the next block | that block's start |
//!
//! # Status
//!
//! This tier is experimental. Because a region iteration can retire a
//! variable number of instructions, an iteration budget does not bound
//! instructions exactly; callers that enforce exact instruction limits must
//! derive the budget conservatively. `SECURITY.md` records a known
//! exact-fuel overshoot failure in background-region compilation.

use cranelift_codegen::Context;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Block as ClifBlock, InstBuilder, MemFlags, Value, types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cranelift_backend as cb;
use crate::ir::Cond;
use crate::x86_64::{CompiledBlock, STOP_FUEL, STOP_NEXT_BLOCK, STOP_UNSUPPORTED};
use risky_core::Instr;

/// Exit code: a conditional branch went to a successor outside the recorded
/// trace or region. `cpu.pc` is that successor; the branch has retired.
pub const TRACE_EXIT_BRANCH: u64 = 3;
/// Exit code: an indirect jump computed a target outside the recorded set.
/// `cpu.pc` is the computed target; the jump has retired.
pub const TRACE_EXIT_INDIRECT: u64 = 4;

static RECORD_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static RECORD_FAILURES: AtomicU64 = AtomicU64::new(0);
static INSTALLED: AtomicU64 = AtomicU64::new(0);
static ENTRIES: AtomicU64 = AtomicU64::new(0);
static BUDGET_EXITS: AtomicU64 = AtomicU64::new(0);
static BRANCH_EXITS: AtomicU64 = AtomicU64::new(0);
static INDIRECT_EXITS: AtomicU64 = AtomicU64::new(0);
static MEMORY_EXITS: AtomicU64 = AtomicU64::new(0);
static LOW_VALUE_EXITS: AtomicU64 = AtomicU64::new(0);
static DEOPTIMIZED: AtomicU64 = AtomicU64::new(0);
static RETIRED_IN_TRACES: AtomicU64 = AtomicU64::new(0);
static RECORD_AND_COMPILE_NS: AtomicU64 = AtomicU64::new(0);
static COMPILE_NS: AtomicU64 = AtomicU64::new(0);
static COMPILED_BLOCKS: AtomicU64 = AtomicU64::new(0);
static COMPILED_INSTRS: AtomicU64 = AtomicU64::new(0);
static COMPILED_BYTES: AtomicU64 = AtomicU64::new(0);
static BACKGROUND_QUEUED: AtomicU64 = AtomicU64::new(0);
static BACKGROUND_READY: AtomicU64 = AtomicU64::new(0);
static PERSISTENT_HITS: AtomicU64 = AtomicU64::new(0);
static PERSISTENT_WRITES: AtomicU64 = AtomicU64::new(0);
static HOISTED_MEMORY_BASES: AtomicU64 = AtomicU64::new(0);
static HOISTED_MEMORY_ACCESSES: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the process-wide counters for this module, returned by
/// [`stats`].
///
/// The counters are diagnostics with no effect on execution. They are
/// shared by every runtime in the process and updated with relaxed atomics,
/// so a snapshot taken while other threads run is not a consistent cut.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TraceStats {
    /// Candidate recordings attempted.
    pub record_attempts: u64,
    /// Candidate recordings that did not produce a cyclic trace.
    pub record_failures: u64,
    /// Traces compiled and installed.
    pub installed: u64,
    /// Calls into installed traces.
    pub entries: u64,
    /// Returns caused by the per-call iteration budget.
    pub budget_exits: u64,
    /// Conditional-branch guard exits.
    pub branch_exits: u64,
    /// Indirect-target guard exits.
    pub indirect_exits: u64,
    /// Guest-memory fast-window exits.
    pub memory_exits: u64,
    /// Guard exits before the trace completed eight useful iterations.
    pub low_value_exits: u64,
    /// Traces disabled after repeated low-value exits.
    pub deoptimized: u64,
    /// Guest instructions retired inside installed traces.
    pub retired_in_traces: u64,
    /// Wall time spent recording candidates plus compiling successes.
    pub record_and_compile_ns: u64,
    /// Wall time spent in Cranelift compilation for successful candidates.
    pub compile_ns: u64,
    /// Sum of recorded basic blocks across installed traces.
    pub compiled_blocks: u64,
    /// Sum of guest instructions per iteration across installed traces.
    pub compiled_instrs: u64,
    /// Sum of native bytes emitted across installed traces.
    pub compiled_bytes: u64,
    /// Regions queued for off-thread Cranelift compilation.
    pub background_queued: u64,
    /// Off-thread compilations installed by the execution thread.
    pub background_ready: u64,
    /// Valid native-region cache files reused.
    pub persistent_hits: u64,
    /// Native-region cache files written successfully.
    pub persistent_writes: u64,
    /// Invariant load/store base registers guarded once at region entry.
    pub hoisted_memory_bases: u64,
    /// Static memory instructions whose repeated checks were hoisted.
    pub hoisted_memory_accesses: u64,
}

/// Set every counter reported by [`stats`] to 0.
pub fn reset_stats() {
    for counter in [
        &RECORD_ATTEMPTS,
        &RECORD_FAILURES,
        &INSTALLED,
        &ENTRIES,
        &BUDGET_EXITS,
        &BRANCH_EXITS,
        &INDIRECT_EXITS,
        &MEMORY_EXITS,
        &LOW_VALUE_EXITS,
        &DEOPTIMIZED,
        &RETIRED_IN_TRACES,
        &RECORD_AND_COMPILE_NS,
        &COMPILE_NS,
        &COMPILED_BLOCKS,
        &COMPILED_INSTRS,
        &COMPILED_BYTES,
        &BACKGROUND_QUEUED,
        &BACKGROUND_READY,
        &PERSISTENT_HITS,
        &PERSISTENT_WRITES,
        &HOISTED_MEMORY_BASES,
        &HOISTED_MEMORY_ACCESSES,
    ] {
        counter.store(0, Ordering::Relaxed);
    }
}

/// Read the process-wide counters. See [`TraceStats`].
#[must_use]
pub fn stats() -> TraceStats {
    TraceStats {
        record_attempts: RECORD_ATTEMPTS.load(Ordering::Relaxed),
        record_failures: RECORD_FAILURES.load(Ordering::Relaxed),
        installed: INSTALLED.load(Ordering::Relaxed),
        entries: ENTRIES.load(Ordering::Relaxed),
        budget_exits: BUDGET_EXITS.load(Ordering::Relaxed),
        branch_exits: BRANCH_EXITS.load(Ordering::Relaxed),
        indirect_exits: INDIRECT_EXITS.load(Ordering::Relaxed),
        memory_exits: MEMORY_EXITS.load(Ordering::Relaxed),
        low_value_exits: LOW_VALUE_EXITS.load(Ordering::Relaxed),
        deoptimized: DEOPTIMIZED.load(Ordering::Relaxed),
        retired_in_traces: RETIRED_IN_TRACES.load(Ordering::Relaxed),
        record_and_compile_ns: RECORD_AND_COMPILE_NS.load(Ordering::Relaxed),
        compile_ns: COMPILE_NS.load(Ordering::Relaxed),
        compiled_blocks: COMPILED_BLOCKS.load(Ordering::Relaxed),
        compiled_instrs: COMPILED_INSTRS.load(Ordering::Relaxed),
        compiled_bytes: COMPILED_BYTES.load(Ordering::Relaxed),
        background_queued: BACKGROUND_QUEUED.load(Ordering::Relaxed),
        background_ready: BACKGROUND_READY.load(Ordering::Relaxed),
        persistent_hits: PERSISTENT_HITS.load(Ordering::Relaxed),
        persistent_writes: PERSISTENT_WRITES.load(Ordering::Relaxed),
        hoisted_memory_bases: HOISTED_MEMORY_BASES.load(Ordering::Relaxed),
        hoisted_memory_accesses: HOISTED_MEMORY_ACCESSES.load(Ordering::Relaxed),
    }
}

#[doc(hidden)]
pub fn note_record_attempt() {
    RECORD_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
}
#[doc(hidden)]
pub fn note_record_failure() {
    RECORD_FAILURES.fetch_add(1, Ordering::Relaxed);
}
#[doc(hidden)]
pub fn note_installed() {
    INSTALLED.fetch_add(1, Ordering::Relaxed);
}
#[doc(hidden)]
pub fn note_entry(retired: u64, code: u64, low_value: bool) {
    ENTRIES.fetch_add(1, Ordering::Relaxed);
    RETIRED_IN_TRACES.fetch_add(retired, Ordering::Relaxed);
    match code {
        STOP_NEXT_BLOCK => {
            BUDGET_EXITS.fetch_add(1, Ordering::Relaxed);
        }
        TRACE_EXIT_BRANCH => {
            BRANCH_EXITS.fetch_add(1, Ordering::Relaxed);
        }
        TRACE_EXIT_INDIRECT => {
            INDIRECT_EXITS.fetch_add(1, Ordering::Relaxed);
        }
        STOP_UNSUPPORTED => {
            MEMORY_EXITS.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
    if low_value {
        LOW_VALUE_EXITS.fetch_add(1, Ordering::Relaxed);
    }
}
#[doc(hidden)]
pub fn note_deoptimized() {
    DEOPTIMIZED.fetch_add(1, Ordering::Relaxed);
}
#[doc(hidden)]
pub fn note_record_and_compile_ns(ns: u64) {
    RECORD_AND_COMPILE_NS.fetch_add(ns, Ordering::Relaxed);
}
#[doc(hidden)]
pub fn note_compiled(ns: u64, blocks: u64, instrs: u64, bytes: u64) {
    COMPILE_NS.fetch_add(ns, Ordering::Relaxed);
    COMPILED_BLOCKS.fetch_add(blocks, Ordering::Relaxed);
    COMPILED_INSTRS.fetch_add(instrs, Ordering::Relaxed);
    COMPILED_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn note_background_queued() {
    BACKGROUND_QUEUED.fetch_add(1, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn note_background_ready() {
    BACKGROUND_READY.fetch_add(1, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn note_persistent_hit() {
    PERSISTENT_HITS.fetch_add(1, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn note_persistent_write() {
    PERSISTENT_WRITES.fetch_add(1, Ordering::Relaxed);
}

fn note_memory_hoist(bases: u64, accesses: u64) {
    HOISTED_MEMORY_BASES.fetch_add(bases, Ordering::Relaxed);
    HOISTED_MEMORY_ACCESSES.fetch_add(accesses, Ordering::Relaxed);
}

/// The resume pc for a side exit: a compile-time constant (guard / budget /
/// memory fault), or a runtime value (mispredicted indirect target).
enum ExitPc {
    Const(u64),
    Val(Value),
}

/// How a [`TraceBlock`] ends, including the successor observed while
/// recording. The compiled trace continues only along that successor.
#[derive(Clone, Copy, Debug)]
pub enum TraceTerm {
    /// Conditional branch. The other direction exits with
    /// [`TRACE_EXIT_BRANCH`].
    Branch {
        /// Condition applied as `x[rs1] cond x[rs2]`; must be `EQ`, `NE`,
        /// `LT`, `GE`, `LO`, or `HS`.
        cond: Cond,
        /// First compared guest register.
        rs1: u8,
        /// Second compared guest register.
        rs2: u8,
        /// Guest PC when the condition holds.
        taken_pc: u64,
        /// Guest PC when it does not.
        fall_pc: u64,
        /// Whether the branch was taken while recording.
        recorded_taken: bool,
    },
    /// Direct jump (`jal`).
    Jump {
        /// Guest PC of the next recorded block.
        target_pc: u64,
        /// Guest register that receives `link_pc`; 0 for none.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
    },
    /// Indirect jump (`jalr`) to `(x[rs1] + imm) & !1`. Any other target
    /// exits with [`TRACE_EXIT_INDIRECT`].
    Indirect {
        /// Guest base register, read before `link_reg` is written.
        rs1: u8,
        /// Signed offset.
        imm: i64,
        /// Guest register that receives `link_pc`; 0 for none.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
        /// Target observed while recording.
        recorded_target: u64,
    },
}

impl TraceTerm {
    /// Successor observed while recording: `taken_pc` or `fall_pc` per
    /// `recorded_taken`, `target_pc`, or `recorded_target`.
    #[must_use]
    pub fn recorded_succ(&self) -> u64 {
        match *self {
            TraceTerm::Branch {
                taken_pc,
                fall_pc,
                recorded_taken,
                ..
            } => {
                if recorded_taken {
                    taken_pc
                } else {
                    fall_pc
                }
            }
            TraceTerm::Jump { target_pc, .. } => target_pc,
            TraceTerm::Indirect {
                recorded_target, ..
            } => recorded_target,
        }
    }
}

/// One guest basic block on a [`RecordedTrace`].
#[derive(Clone)]
pub struct TraceBlock {
    /// Guest PC of the first instruction.
    pub start_pc: u64,
    /// Instructions before the terminator as `(pc, instruction, length)`;
    /// `length` is 8 for a fused pair, which retires two instructions.
    pub body: Vec<(u64, Instr, u64)>,
    /// Instructions retired by the whole block, including the terminator.
    pub instr_count: u32,
    /// How the block ends.
    pub term: TraceTerm,
}

/// A recorded loop: `blocks` in execution order, starting at `head_pc`,
/// where each block's recorded successor is the next block and the last
/// block's recorded successor is `head_pc`.
#[derive(Clone)]
pub struct RecordedTrace {
    /// Loop head. One budget unit is consumed per pass through it.
    pub head_pc: u64,
    /// Blocks in execution order; `blocks[0]` must start at `head_pc`
    /// (not checked).
    pub blocks: Vec<TraceBlock>,
}

/// How a [`RegionBlock`] ends. A successor that is the start of a block in
/// the same region stays in compiled code; any other successor exits.
#[derive(Clone, Debug)]
pub enum RegionTerm {
    /// Conditional branch. A successor outside the region exits with
    /// [`TRACE_EXIT_BRANCH`].
    Branch {
        /// Condition applied as `x[rs1] cond x[rs2]`; must be `EQ`, `NE`,
        /// `LT`, `GE`, `LO`, or `HS`.
        cond: Cond,
        /// First compared guest register.
        rs1: u8,
        /// Second compared guest register.
        rs2: u8,
        /// Guest PC when the condition holds.
        taken_pc: u64,
        /// Guest PC when it does not.
        fall_pc: u64,
    },
    /// Direct jump. A target outside the region exits with
    /// [`TRACE_EXIT_BRANCH`].
    Jump {
        /// Guest PC to continue at.
        target_pc: u64,
        /// Guest register that receives `link_pc`; 0 for none.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
    },
    /// Indirect jump to `(x[rs1] + imm) & !1`. A computed target not in
    /// `targets`, or not in the region, exits with [`TRACE_EXIT_INDIRECT`].
    Indirect {
        /// Guest base register, read before `link_reg` is written.
        rs1: u8,
        /// Signed offset.
        imm: i64,
        /// Guest register that receives `link_pc`; 0 for none.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
        /// Targets observed while recording.
        targets: Vec<u64>,
    },
}

/// One guest basic block in a [`RecordedRegion`].
#[derive(Clone, Debug)]
pub struct RegionBlock {
    /// Guest PC of the first instruction; unique within the region.
    pub start_pc: u64,
    /// Instructions before the terminator as `(pc, instruction, length)`;
    /// `length` is 8 for a fused pair, which retires two instructions.
    pub body: Vec<(u64, Instr, u64)>,
    /// Instructions retired by the whole block, including the terminator.
    pub instr_count: u32,
    /// How the block ends.
    pub term: RegionTerm,
}

/// A recorded subgraph of guest blocks with a single loop head.
///
/// The compiled code consumes one budget unit each time control reaches
/// `head_pc`. Every cycle in the subgraph must pass through `head_pc`; the
/// compiler does not check this, and a cycle that avoids the head is not
/// bounded by the budget.
#[derive(Clone, Debug)]
pub struct RecordedRegion {
    /// Entry and loop head; one block must start here.
    pub head_pc: u64,
    /// Blocks in any order.
    pub blocks: Vec<RegionBlock>,
}

/// How an [`AotBlock`] ends. A successor that starts a block of the same
/// [`AotFunction`] stays in compiled code; any other successor exits with
/// [`STOP_NEXT_BLOCK`].
#[derive(Clone, Debug)]
pub enum AotTerm {
    /// Conditional branch.
    Branch {
        /// Condition applied as `x[rs1] cond x[rs2]`; must be `EQ`, `NE`,
        /// `LT`, `GE`, `LO`, or `HS`.
        cond: Cond,
        /// First compared guest register.
        rs1: u8,
        /// Second compared guest register.
        rs2: u8,
        /// Guest PC when the condition holds.
        taken_pc: u64,
        /// Guest PC when it does not.
        fall_pc: u64,
    },
    /// Direct jump or call.
    Jump {
        /// Guest PC to continue at.
        target_pc: u64,
        /// Guest register that receives `link_pc`; 0 for none.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
    },
    /// Indirect jump, call, or return to `(x[rs1] + imm) & !1`, resolved
    /// against the function's block start PCs at run time.
    Indirect {
        /// Guest base register, read before `link_reg` is written.
        rs1: u8,
        /// Signed offset.
        imm: i64,
        /// Guest register that receives `link_pc`; 0 for none.
        link_reg: u8,
        /// Return address (the PC after the jump).
        link_pc: u64,
    },
    /// An instruction left to the runtime, such as `ecall` or `ebreak`.
    /// Exits with [`STOP_UNSUPPORTED`] before it executes.
    RuntimeExit {
        /// Guest PC of that instruction.
        pc: u64,
    },
    /// The block's last instruction is followed by the function end or by
    /// another block start, with no control transfer.
    Fallthrough {
        /// Guest PC of the next instruction.
        next_pc: u64,
    },
}

/// One guest basic block of an [`AotFunction`]. Each block start is also an
/// entry point.
#[derive(Clone, Debug)]
pub struct AotBlock {
    /// Guest PC of the first instruction; unique within the function.
    pub start_pc: u64,
    /// Instructions before the terminator as `(pc, instruction, length)`;
    /// `length` is 8 for a fused pair, which retires two instructions.
    pub body: Vec<(u64, Instr, u64)>,
    /// Instructions retired if the body and terminator run. A
    /// [`AotTerm::RuntimeExit`] terminator is not counted. The block runs
    /// only if at least this much fuel remains.
    pub instr_count: u32,
    /// How the block ends.
    pub term: AotTerm,
}

/// A guest function compiled as one unit by [`compile_aot_function`].
///
/// The compiled code starts at the block whose `start_pc` equals `cpu.pc`
/// on entry, so the runtime can enter at any block (for example when a call
/// returns into the middle of the function). If `cpu.pc` matches no block,
/// the code returns [`STOP_NEXT_BLOCK`] without executing anything.
#[derive(Clone, Debug)]
pub struct AotFunction {
    /// Guest PC of the function symbol; one block must start here.
    pub start_pc: u64,
    /// Guest PC one past the function's last byte; must exceed `start_pc`.
    pub end_pc: u64,
    /// Blocks in any order.
    pub blocks: Vec<AotBlock>,
}

/// Returns `true` if `i` may appear in a block body passed to this module:
/// RV64I and M-extension integer instructions, integer loads and stores,
/// `fence`, `fence.i` (both compiled as no-ops), and the fused
/// `lui`/`auipc`+`addi` and zero/sign-extension forms. The compile
/// functions return `None` for any body containing another instruction.
#[must_use]
pub fn body_supported(i: &Instr) -> bool {
    cb::direct_supported(i)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MemoryKind {
    Load,
    Store,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InvariantAccess {
    kind: MemoryKind,
    rs1: u8,
    imm: i64,
    width: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InductionAccess {
    kind: MemoryKind,
    base: u8,
    bound: u8,
    delta: u64,
    imm: i64,
    width: u8,
}

#[derive(Default)]
struct MemoryHoistPlan {
    load_bases: u32,
    store_bases: u32,
    accesses: Vec<InvariantAccess>,
    induction_accesses: Vec<InductionAccess>,
}

/// Return the integer destination register for every instruction accepted by
/// `direct_supported`. `None` means no xreg write; an unsupported instruction
/// is rejected before this helper is called.
fn body_write(instr: &Instr) -> Option<u8> {
    use Instr as I;
    match *instr {
        I::Lui { rd, .. }
        | I::Auipc { rd, .. }
        | I::Addi { rd, .. }
        | I::Addiw { rd, .. }
        | I::Andi { rd, .. }
        | I::Ori { rd, .. }
        | I::Xori { rd, .. }
        | I::Slti { rd, .. }
        | I::Sltiu { rd, .. }
        | I::Slli { rd, .. }
        | I::Srli { rd, .. }
        | I::Srai { rd, .. }
        | I::Slliw { rd, .. }
        | I::Srliw { rd, .. }
        | I::Sraiw { rd, .. }
        | I::Add { rd, .. }
        | I::Sub { rd, .. }
        | I::And { rd, .. }
        | I::Or { rd, .. }
        | I::Xor { rd, .. }
        | I::Sll { rd, .. }
        | I::Srl { rd, .. }
        | I::Sra { rd, .. }
        | I::Slt { rd, .. }
        | I::Sltu { rd, .. }
        | I::Addw { rd, .. }
        | I::Subw { rd, .. }
        | I::Sllw { rd, .. }
        | I::Srlw { rd, .. }
        | I::Sraw { rd, .. }
        | I::Mul { rd, .. }
        | I::Mulw { rd, .. }
        | I::Mulh { rd, .. }
        | I::Mulhu { rd, .. }
        | I::Mulhsu { rd, .. }
        | I::Div { rd, .. }
        | I::Divu { rd, .. }
        | I::Rem { rd, .. }
        | I::Remu { rd, .. }
        | I::Divw { rd, .. }
        | I::Divuw { rd, .. }
        | I::Remw { rd, .. }
        | I::Remuw { rd, .. }
        | I::Lb { rd, .. }
        | I::Lbu { rd, .. }
        | I::Lh { rd, .. }
        | I::Lhu { rd, .. }
        | I::Lw { rd, .. }
        | I::Lwu { rd, .. }
        | I::Ld { rd, .. }
        | I::FusedAuipcAddi { rd, .. }
        | I::FusedLuiAddi { rd, .. }
        | I::FusedZext32 { rd, .. }
        | I::FusedSext32 { rd, .. } => Some(rd),
        I::Sb { .. } | I::Sh { .. } | I::Sw { .. } | I::Sd { .. } | I::Fence | I::FenceI => None,
        _ => unreachable!("body_supported pre-validated: {instr:?}"),
    }
}

fn memory_access(instr: &Instr) -> Option<InvariantAccess> {
    use Instr as I;
    let (kind, rs1, imm, width) = match *instr {
        I::Lb { rs1, imm, .. } | I::Lbu { rs1, imm, .. } => (MemoryKind::Load, rs1, imm, 1),
        I::Lh { rs1, imm, .. } | I::Lhu { rs1, imm, .. } => (MemoryKind::Load, rs1, imm, 2),
        I::Lw { rs1, imm, .. } | I::Lwu { rs1, imm, .. } => (MemoryKind::Load, rs1, imm, 4),
        I::Ld { rs1, imm, .. } => (MemoryKind::Load, rs1, imm, 8),
        I::Sb { rs1, imm, .. } => (MemoryKind::Store, rs1, imm, 1),
        I::Sh { rs1, imm, .. } => (MemoryKind::Store, rs1, imm, 2),
        I::Sw { rs1, imm, .. } => (MemoryKind::Store, rs1, imm, 4),
        I::Sd { rs1, imm, .. } => (MemoryKind::Store, rs1, imm, 8),
        _ => return None,
    };
    Some(InvariantAccess {
        kind,
        rs1,
        imm,
        width,
    })
}

fn memory_hoist_plan(region: &RecordedRegion) -> MemoryHoistPlan {
    let mut written = 0u32;
    let mut write_counts = [0u16; 32];
    let mut self_add_delta = [None; 32];
    for block in &region.blocks {
        for (_, instr, _) in &block.body {
            if let Some(reg) = body_write(instr)
                && reg != 0
            {
                written |= 1u32 << reg;
                write_counts[reg as usize] += 1;
                if let Instr::Addi { rd, rs1, imm } = *instr
                    && rd == rs1
                    && imm > 0
                {
                    self_add_delta[reg as usize] = Some(imm as u64);
                }
            }
        }
        let link_reg = match block.term {
            RegionTerm::Jump { link_reg, .. } | RegionTerm::Indirect { link_reg, .. } => link_reg,
            RegionTerm::Branch { .. } => 0,
        };
        if link_reg != 0 {
            written |= 1u32 << link_reg;
            write_counts[link_reg as usize] += 1;
        }
    }

    let mut plan = MemoryHoistPlan::default();
    for block in &region.blocks {
        for (_, instr, _) in &block.body {
            let Some(access) = memory_access(instr) else {
                continue;
            };
            if written & (1u32 << access.rs1) != 0 {
                continue;
            }
            let mask = 1u32 << access.rs1;
            match access.kind {
                MemoryKind::Load => plan.load_bases |= mask,
                MemoryKind::Store => plan.store_bases |= mask,
            }
            if !plan.accesses.contains(&access) {
                plan.accesses.push(access);
            }
        }
    }

    // Single-block counted pointer loops are common in compiled C:
    //   load/store [p + k]; p += stride; if p != end { backedge }
    // Guard the first and last effective addresses once at entry. Because the
    // fast window is contiguous, all intermediate addresses are covered.
    if let [block] = region.blocks.as_slice()
        && let RegionTerm::Branch {
            cond: Cond::NE,
            rs1,
            rs2,
            taken_pc,
            ..
        } = block.term
        && taken_pc == region.head_pc
    {
        for (base, bound) in [(rs1, rs2), (rs2, rs1)] {
            let Some(delta) = self_add_delta[base as usize] else {
                continue;
            };
            if write_counts[base as usize] != 1 || write_counts[bound as usize] != 0 {
                continue;
            }
            let Some(update_index) = block.body.iter().position(|(_, instr, _)| {
                matches!(
                    instr,
                    Instr::Addi {
                        rd,
                        rs1,
                        imm
                    } if *rd == base && *rs1 == base && *imm == delta as i64
                )
            }) else {
                continue;
            };
            let accesses: Vec<_> = block
                .body
                .iter()
                .enumerate()
                .filter_map(|(index, (_, instr, _))| {
                    memory_access(instr)
                        .filter(|access| access.rs1 == base)
                        .map(|access| (index, access))
                })
                .collect();
            if accesses.is_empty() || accesses.iter().any(|(index, _)| *index >= update_index) {
                continue;
            }
            // The entry guard checks the alignment of the first and last
            // addresses only; every intermediate address is aligned only if
            // the stride is a multiple of each access width.
            if accesses
                .iter()
                .any(|(_, access)| delta % u64::from(access.width) != 0)
            {
                continue;
            }
            for (_, access) in accesses {
                let induction = InductionAccess {
                    kind: access.kind,
                    base,
                    bound,
                    delta,
                    imm: access.imm,
                    width: access.width,
                };
                if !plan.induction_accesses.contains(&induction) {
                    plan.induction_accesses.push(induction);
                }
                let mask = 1u32 << base;
                match access.kind {
                    MemoryKind::Load => plan.load_bases |= mask,
                    MemoryKind::Store => plan.store_bases |= mask,
                }
            }
        }
    }

    if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
        let mut memory_instructions = 0usize;
        let mut memory_bases = 0u32;
        for (_, instr, _) in region.blocks.iter().flat_map(|block| &block.body) {
            if let Some(access) = memory_access(instr) {
                memory_instructions += 1;
                memory_bases |= 1u32 << access.rs1;
            }
        }
        eprintln!(
            "region memory-hoist: memory_instrs={memory_instructions} memory_bases={memory_bases:#010x} written_xregs={written:#010x} hoisted_bases={} invariant_accesses={} induction_accesses={}",
            (plan.load_bases | plan.store_bases).count_ones(),
            plan.accesses.len(),
            plan.induction_accesses.len()
        );
    }
    plan
}

struct T<'a> {
    b: FunctionBuilder<'a>,
    cpu: Value,
    xr: [Variable; 32],
    retired: Variable,
    iters: Variable,
    load_win: Option<(Value, Value, Value)>,
    store_win: Option<(Value, Value, Value)>,
    hoisted_load_bases: u32,
    hoisted_store_bases: u32,
}

impl T<'_> {
    fn rd(&mut self, r: u8) -> Value {
        if r == 0 {
            self.b.ins().iconst(types::I64, 0)
        } else {
            self.b.use_var(self.xr[r as usize])
        }
    }
    fn wr(&mut self, r: u8, v: Value) {
        if r != 0 {
            self.b.def_var(self.xr[r as usize], v);
        }
    }
    fn sext_w(&mut self, v: Value) -> Value {
        let lo = self.b.ins().ireduce(types::I32, v);
        self.b.ins().sextend(types::I64, lo)
    }

    /// Flush all guest registers to `Cpu64`, add `retired (+extra)` to
    /// `cpu.instret`, set `cpu.pc`, and return `code`. Filled in its OWN
    /// block so guest-visible state is exact at every side exit, and so the
    /// `exit_pc` const is materialised here (never appended to the
    /// predecessor block after its terminating `brif`). For an indirect
    /// mispredict the pc is a value computed in the (dominating) predecessor.
    fn side_exit(&mut self, blk: ClifBlock, exit_pc: ExitPc, extra: u32, code: u64) {
        self.b.switch_to_block(blk);
        self.b.seal_block(blk);
        for r in 1..32u8 {
            let v = self.b.use_var(self.xr[r as usize]);
            self.b
                .ins()
                .store(MemFlags::trusted(), v, self.cpu, cb::xreg_off(r));
        }
        let cur = self
            .b
            .ins()
            .load(types::I64, MemFlags::trusted(), self.cpu, cb::instret_off());
        let ret = self.b.use_var(self.retired);
        let mut add = self.b.ins().iadd(cur, ret);
        if extra > 0 {
            add = self.b.ins().iadd_imm(add, i64::from(extra));
        }
        self.b
            .ins()
            .store(MemFlags::trusted(), add, self.cpu, cb::instret_off());
        let pcv = match exit_pc {
            ExitPc::Const(c) => self.b.ins().iconst(types::I64, c as i64),
            ExitPc::Val(v) => v,
        };
        self.b
            .ins()
            .store(MemFlags::trusted(), pcv, self.cpu, cb::pc_off());
        let c = self.b.ins().iconst(types::I64, code as i64);
        self.b.ins().return_(&[c]);
    }

    /// Checked host address for a load/store: on a fast-window miss, branch
    /// to a fresh side-exit that resumes the faulting instruction in the
    /// interpreter (`STOP_UNSUPPORTED`) with `retired + partial` accounted.
    #[allow(clippy::too_many_arguments)]
    fn checked_addr(
        &mut self,
        rs1: u8,
        imm: i64,
        width: u8,
        win: (Value, Value, Value),
        pc: u64,
        partial: u32,
        kind: MemoryKind,
    ) -> Value {
        let (wbase, wsize, whost) = win;
        let base = self.rd(rs1);
        let addr = self.b.ins().iadd_imm(base, imm);
        let off = self.b.ins().isub(addr, wbase);
        let mask = match kind {
            MemoryKind::Load => self.hoisted_load_bases,
            MemoryKind::Store => self.hoisted_store_bases,
        };
        if mask & (1u32 << rs1) != 0 {
            return self.b.ins().iadd(whost, off);
        }
        let mut ok = self.b.ins().icmp(IntCC::UnsignedLessThan, off, wsize);
        if width > 1 {
            let end = self.b.ins().iadd_imm(off, i64::from(width - 1));
            let ok2 = self.b.ins().icmp(IntCC::UnsignedLessThan, end, wsize);
            ok = self.b.ins().band(ok, ok2);
            let aligned = self.aligned(addr, width);
            ok = self.b.ins().band(ok, aligned);
        }
        if kind == MemoryKind::Store {
            let clear = self.not_reserved(addr);
            ok = self.b.ins().band(ok, clear);
        }
        let cont = self.b.create_block();
        let miss = self.b.create_block();
        self.b.ins().brif(ok, cont, &[], miss, &[]);
        self.b.seal_block(cont);
        // Fill the miss side-exit (resumes the faulting instr in interp),
        // then continue in `cont`.
        self.side_exit(miss, ExitPc::Const(pc), partial, STOP_UNSUPPORTED);
        self.b.switch_to_block(cont);
        self.b.ins().iadd(whost, off)
    }

    /// Validate each exact invariant-base access once before the region's
    /// first iteration. This deliberately repeats the normal fast-window
    /// predicate (rather than compressing accesses into a range), preserving
    /// wrapping-address semantics exactly. A failure resumes at the head
    /// before any guest instruction has retired.
    fn guard_invariant_accesses(
        &mut self,
        head_pc: u64,
        accesses: &[InvariantAccess],
        induction_accesses: &[InductionAccess],
        success: ClifBlock,
    ) {
        let mut all_ok = None;
        for access in accesses {
            let win = match access.kind {
                MemoryKind::Load => self.load_win.expect("scanned"),
                MemoryKind::Store => self.store_win.expect("scanned"),
            };
            let base = self.rd(access.rs1);
            let addr = self.b.ins().iadd_imm(base, access.imm);
            let mut ok = self.window_contains(win, addr, access.width);
            if access.kind == MemoryKind::Store {
                let clear = self.not_reserved(addr);
                ok = self.b.ins().band(ok, clear);
            }
            all_ok = Some(match all_ok {
                Some(previous) => self.b.ins().band(previous, ok),
                None => ok,
            });
        }
        for access in induction_accesses {
            let win = match access.kind {
                MemoryKind::Load => self.load_win.expect("scanned"),
                MemoryKind::Store => self.store_win.expect("scanned"),
            };
            let base = self.rd(access.base);
            let bound = self.rd(access.bound);
            let forward = self.b.ins().icmp(IntCC::UnsignedGreaterThan, bound, base);
            let distance = self.b.ins().isub(bound, base);
            let delta = self.b.ins().iconst(types::I64, access.delta as i64);
            let remainder = self.b.ins().urem(distance, delta);
            let aligned = self.b.ins().icmp_imm(IntCC::Equal, remainder, 0);
            let shape_ok = self.b.ins().band(forward, aligned);

            let first = self.b.ins().iadd_imm(base, access.imm);
            let last_base = self.b.ins().iadd_imm(bound, -(access.delta as i64));
            let last = self.b.ins().iadd_imm(last_base, access.imm);
            let monotonic = self
                .b
                .ins()
                .icmp(IntCC::UnsignedGreaterThanOrEqual, last, first);
            let first_ok = self.window_contains(win, first, access.width);
            let last_ok = self.window_contains(win, last, access.width);
            let endpoints_ok = self.b.ins().band(first_ok, last_ok);
            let range_ok = self.b.ins().band(monotonic, endpoints_ok);
            let mut ok = self.b.ins().band(shape_ok, range_ok);
            if access.kind == MemoryKind::Store {
                // Every store granule lies in [first & !7, last & !7];
                // require the reserved granule to be outside that range.
                let reserved = self.reserved_granule();
                let first_granule = self.b.ins().band_imm(first, -8);
                let last_granule = self.b.ins().band_imm(last, -8);
                let below = self.b.ins().icmp(IntCC::UnsignedLessThan, reserved, first_granule);
                let above = self.b.ins().icmp(IntCC::UnsignedGreaterThan, reserved, last_granule);
                let outside = self.b.ins().bor(below, above);
                ok = self.b.ins().band(ok, outside);
            }
            all_ok = Some(match all_ok {
                Some(previous) => self.b.ins().band(previous, ok),
                None => ok,
            });
        }
        if let Some(ok) = all_ok {
            let miss = self.b.create_block();
            self.b.ins().brif(ok, success, &[], miss, &[]);
            self.side_exit(miss, ExitPc::Const(head_pc), 0, STOP_UNSUPPORTED);
        } else {
            self.b.ins().jump(success, &[]);
        }
    }

    fn window_contains(&mut self, win: (Value, Value, Value), addr: Value, width: u8) -> Value {
        let (wbase, wsize, _) = win;
        let off = self.b.ins().isub(addr, wbase);
        let mut ok = self.b.ins().icmp(IntCC::UnsignedLessThan, off, wsize);
        if width > 1 {
            let end = self.b.ins().iadd_imm(off, i64::from(width - 1));
            let end_ok = self.b.ins().icmp(IntCC::UnsignedLessThan, end, wsize);
            ok = self.b.ins().band(ok, end_ok);
            let aligned = self.aligned(addr, width);
            ok = self.b.ins().band(ok, aligned);
        }
        ok
    }

    /// Current `cpu.jit_reservation_granule`.
    fn reserved_granule(&mut self) -> Value {
        self.b.ins().load(
            types::I64,
            MemFlags::trusted(),
            self.cpu,
            core::mem::offset_of!(risky_core::Cpu64, jit_reservation_granule) as i32,
        )
    }

    /// True if a store to `addr` is outside the 8-byte granule of any LR
    /// reservation. Stores into that granule must leave native code so the
    /// interpreter clears the reservation.
    fn not_reserved(&mut self, addr: Value) -> Value {
        let granule = self.b.ins().band_imm(addr, -8);
        let reserved = self.reserved_granule();
        self.b.ins().icmp(IntCC::NotEqual, granule, reserved)
    }

    /// `addr % width == 0` as a Cranelift boolean. Misaligned accesses must
    /// leave native code so the interpreter raises the misaligned trap.
    fn aligned(&mut self, addr: Value, width: u8) -> Value {
        let low = self.b.ins().band_imm(addr, i64::from(width - 1));
        self.b.ins().icmp_imm(IntCC::Equal, low, 0)
    }
}

/// Compile a guest function into one multi-entry unit.
///
/// The third entry argument is an exact instruction budget: before each
/// block the code checks that the remaining budget covers the block's
/// `instr_count` and otherwise returns [`STOP_FUEL`]. Entry dispatch,
/// indirect jumps, and exits are described on [`AotFunction`], [`AotTerm`],
/// and in the module documentation.
///
/// Returns `None` if `blocks` is empty, `start_pc >= end_pc`, no block
/// starts at `start_pc`, a body contains an instruction rejected by
/// [`body_supported`], a branch condition is unsupported, or Cranelift
/// fails or emits code that needs relocations.
#[must_use]
pub fn compile_aot_function(function: &AotFunction) -> Option<CompiledBlock> {
    if function.blocks.is_empty()
        || function.start_pc >= function.end_pc
        || !function
            .blocks
            .iter()
            .any(|block| block.start_pc == function.start_pc)
    {
        return None;
    }
    for block in &function.blocks {
        if block
            .body
            .iter()
            .any(|(_, instruction, _)| !cb::direct_supported(instruction))
        {
            return None;
        }
        if let AotTerm::Branch { cond, .. } = block.term {
            cb::cond_cc(cond)?;
        }
    }

    let needs_load = function
        .blocks
        .iter()
        .any(|block| block.body.iter().any(|(_, instruction, _)| is_load(instruction)));
    let needs_store = function
        .blocks
        .iter()
        .any(|block| block.body.iter().any(|(_, instruction, _)| is_store(instruction)));
    let isa = cb::host_isa();
    let ptr = isa.pointer_type();
    let mut ctx = Context::new();
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(types::I64));
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let mut fbctx = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fbctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        let dispatch = builder.create_block();
        let unknown = builder.create_block();
        let body_blocks: Vec<_> = function
            .blocks
            .iter()
            .map(|_| builder.create_block())
            .collect();
        let by_pc: std::collections::HashMap<_, _> = function
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.start_pc, body_blocks[index]))
            .collect();
        let xr: [Variable; 32] =
            std::array::from_fn(|index| Variable::from_u32(index as u32));
        let retired = Variable::from_u32(32);
        let fuel = Variable::from_u32(33);
        let dynamic_pc = Variable::from_u32(34);
        for &variable in &xr {
            builder.declare_var(variable, types::I64);
        }
        builder.declare_var(retired, types::I64);
        builder.declare_var(fuel, types::I64);
        builder.declare_var(dynamic_pc, types::I64);

        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let cpu = builder.block_params(entry)[0];
        let mem = builder.block_params(entry)[1];
        let initial_fuel = builder.block_params(entry)[2];
        for register in 1..32u8 {
            let value = builder.ins().load(
                types::I64,
                MemFlags::trusted(),
                cpu,
                cb::xreg_off(register),
            );
            builder.def_var(xr[register as usize], value);
        }
        let zero = builder.ins().iconst(types::I64, 0);
        builder.def_var(retired, zero);
        builder.def_var(fuel, initial_fuel);
        let initial_pc =
            builder
                .ins()
                .load(types::I64, MemFlags::trusted(), cpu, cb::pc_off());
        builder.def_var(dynamic_pc, initial_pc);
        let load_win = needs_load.then(|| {
            (
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_base_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_size_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_host_off(),
                ),
            )
        });
        let store_win = needs_store.then(|| {
            (
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_base_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_size_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_host_off(),
                ),
            )
        });
        builder.ins().jump(dispatch, &[]);

        let mut translator = T {
            b: builder,
            cpu,
            xr,
            retired,
            iters: fuel,
            load_win,
            store_win,
            hoisted_load_bases: 0,
            hoisted_store_bases: 0,
        };

        // Multi-entry and indirect-target dispatch. FunctionBuilder's SSA
        // construction cannot retroactively add guest-register arguments to
        // `br_table` entries, so use a balanced direct-branch tree. This
        // stays O(log blocks) for large functions and compact for sparse PCs.
        translator.b.switch_to_block(dispatch);
        let pc = translator.b.use_var(dynamic_pc);
        let mut targets: Vec<_> = by_pc
            .iter()
            .map(|(&target_pc, &block)| (target_pc, block))
            .collect();
        targets.sort_unstable_by_key(|&(target_pc, _)| target_pc);
        aot_dispatch_tree(&mut translator, pc, &targets, unknown);
        translator.side_exit(unknown, ExitPc::Val(pc), 0, STOP_NEXT_BLOCK);

        for (block_index, block) in function.blocks.iter().enumerate() {
            translator.b.switch_to_block(body_blocks[block_index]);

            // Exact fuel admission at every multi-entry block. A function may
            // contain loops that do not pass through its ELF symbol start.
            let remaining = translator.b.use_var(translator.iters);
            let enough = translator.b.ins().icmp_imm(
                IntCC::UnsignedGreaterThanOrEqual,
                remaining,
                i64::from(block.instr_count),
            );
            let execute = translator.b.create_block();
            let exhausted = translator.b.create_block();
            translator
                .b
                .ins()
                .brif(enough, execute, &[], exhausted, &[]);
            translator.b.seal_block(execute);
            translator.side_exit(
                exhausted,
                ExitPc::Const(block.start_pc),
                0,
                STOP_FUEL,
            );
            translator.b.switch_to_block(execute);
            let after = translator
                .b
                .ins()
                .iadd_imm(remaining, -i64::from(block.instr_count));
            translator.b.def_var(translator.iters, after);

            let mut partial = 0u32;
            for &(instruction_pc, instruction, length) in &block.body {
                emit_body_instr(&mut translator, instruction, instruction_pc, partial);
                partial += if length == 8 { 2 } else { 1 };
            }
            let current = translator.b.use_var(translator.retired);
            let bumped = translator
                .b
                .ins()
                .iadd_imm(current, i64::from(block.instr_count));
            translator.b.def_var(translator.retired, bumped);

            match block.term {
                AotTerm::Branch {
                    cond,
                    rs1,
                    rs2,
                    taken_pc,
                    fall_pc,
                } => {
                    let left = translator.rd(rs1);
                    let right = translator.rd(rs2);
                    let condition =
                        translator
                            .b
                            .ins()
                            .icmp(cb::cond_cc(cond).expect("validated"), left, right);
                    aot_branch_target(
                        &mut translator,
                        condition,
                        taken_pc,
                        fall_pc,
                        &by_pc,
                    );
                }
                AotTerm::Jump {
                    target_pc,
                    link_reg,
                    link_pc,
                } => {
                    if link_reg != 0 {
                        let link = translator.b.ins().iconst(types::I64, link_pc as i64);
                        translator.wr(link_reg, link);
                    }
                    aot_static_target(&mut translator, target_pc, &by_pc);
                }
                AotTerm::Indirect {
                    rs1,
                    imm,
                    link_reg,
                    link_pc,
                } => {
                    let base = translator.rd(rs1);
                    let raw = translator.b.ins().iadd_imm(base, imm);
                    let target = translator.b.ins().band_imm(raw, -2);
                    if link_reg != 0 {
                        let link = translator.b.ins().iconst(types::I64, link_pc as i64);
                        translator.wr(link_reg, link);
                    }
                    translator.b.def_var(dynamic_pc, target);
                    translator.b.ins().jump(dispatch, &[]);
                }
                AotTerm::RuntimeExit { pc } => {
                    let exit = translator.b.create_block();
                    translator.b.ins().jump(exit, &[]);
                    translator.side_exit(exit, ExitPc::Const(pc), 0, STOP_UNSUPPORTED);
                }
                AotTerm::Fallthrough { next_pc } => {
                    aot_static_target(&mut translator, next_pc, &by_pc);
                }
            }
        }

        translator.b.seal_block(dispatch);
        for &block in &body_blocks {
            translator.b.seal_block(block);
        }
        translator.b.finalize();
    }

    let mut control = cranelift_codegen::control::ControlPlane::default();
    let compiled = match ctx.compile(&*isa, &mut control) {
        Ok(compiled) => compiled,
        Err(error) => {
            if std::env::var_os("RISKY_AOT_DEBUG").is_some() {
                eprintln!(
                    "AOT function {:#x}..{:#x} compile error: {error:?}",
                    function.start_pc, function.end_pc
                );
            }
            return None;
        }
    };
    if !compiled.buffer.relocs().is_empty() {
        return None;
    }
    Some(CompiledBlock {
        start_pc: function.start_pc,
        end_pc: function.end_pc,
        bytes: compiled.code_buffer().to_vec(),
        instr_count: 0,
        link_sites: Vec::new(),
        linked_entry_offset: None,
    })
}

fn aot_dispatch_tree(
    translator: &mut T<'_>,
    pc: Value,
    targets: &[(u64, ClifBlock)],
    unknown: ClifBlock,
) {
    match targets {
        [] => {
            translator.b.ins().jump(unknown, &[]);
        }
        [(target_pc, target)] => {
            let matches =
                translator
                    .b
                    .ins()
                    .icmp_imm(IntCC::Equal, pc, *target_pc as i64);
            translator
                .b
                .ins()
                .brif(matches, *target, &[], unknown, &[]);
        }
        _ => {
            let middle = targets.len() / 2;
            let left = translator.b.create_block();
            let right = translator.b.create_block();
            let choose_right = translator.b.ins().icmp_imm(
                IntCC::UnsignedGreaterThanOrEqual,
                pc,
                targets[middle].0 as i64,
            );
            translator
                .b
                .ins()
                .brif(choose_right, right, &[], left, &[]);
            translator.b.seal_block(left);
            translator.b.switch_to_block(left);
            aot_dispatch_tree(translator, pc, &targets[..middle], unknown);
            translator.b.seal_block(right);
            translator.b.switch_to_block(right);
            aot_dispatch_tree(translator, pc, &targets[middle..], unknown);
        }
    }
}

fn aot_static_target(
    translator: &mut T<'_>,
    target_pc: u64,
    by_pc: &std::collections::HashMap<u64, ClifBlock>,
) {
    if let Some(&target) = by_pc.get(&target_pc) {
        translator.b.ins().jump(target, &[]);
    } else {
        let exit = translator.b.create_block();
        translator.b.ins().jump(exit, &[]);
        translator.side_exit(exit, ExitPc::Const(target_pc), 0, STOP_NEXT_BLOCK);
    }
}

fn aot_branch_target(
    translator: &mut T<'_>,
    condition: Value,
    taken_pc: u64,
    fall_pc: u64,
    by_pc: &std::collections::HashMap<u64, ClifBlock>,
) {
    let taken = by_pc.get(&taken_pc).copied();
    let fall = by_pc.get(&fall_pc).copied();
    match (taken, fall) {
        (Some(taken), Some(fall)) => {
            translator.b.ins().brif(condition, taken, &[], fall, &[]);
        }
        (Some(taken), None) => {
            let exit = translator.b.create_block();
            translator.b.ins().brif(condition, taken, &[], exit, &[]);
            translator.side_exit(exit, ExitPc::Const(fall_pc), 0, STOP_NEXT_BLOCK);
        }
        (None, Some(fall)) => {
            let exit = translator.b.create_block();
            translator.b.ins().brif(condition, exit, &[], fall, &[]);
            translator.side_exit(exit, ExitPc::Const(taken_pc), 0, STOP_NEXT_BLOCK);
        }
        (None, None) => {
            let taken_exit = translator.b.create_block();
            let fall_exit = translator.b.create_block();
            translator
                .b
                .ins()
                .brif(condition, taken_exit, &[], fall_exit, &[]);
            translator.side_exit(
                taken_exit,
                ExitPc::Const(taken_pc),
                0,
                STOP_NEXT_BLOCK,
            );
            translator.side_exit(fall_exit, ExitPc::Const(fall_pc), 0, STOP_NEXT_BLOCK);
        }
    }
}

/// Compile a recorded loop.
///
/// The third entry argument is the number of passes through `head_pc` the
/// code may start; when it reaches 0 at the head the code returns
/// [`STOP_NEXT_BLOCK`] with `cpu.pc = head_pc`. Deviations from the recorded
/// path exit as described in the module documentation.
///
/// Returns `None` if `blocks` is empty, a body contains an instruction
/// rejected by [`body_supported`], a branch condition is unsupported, a
/// recorded successor is neither `head_pc` nor the start of a block in the
/// trace, or Cranelift fails or emits code that needs relocations.
#[must_use]
pub fn compile_trace(tr: &RecordedTrace) -> Option<CompiledBlock> {
    if tr.blocks.is_empty() {
        return None;
    }
    for blk in &tr.blocks {
        if blk.body.iter().any(|(_, i, _)| !cb::direct_supported(i)) {
            return None;
        }
        if let TraceTerm::Branch { cond, .. } = blk.term {
            cb::cond_cc(cond)?;
        }
    }
    let needs_load = tr
        .blocks
        .iter()
        .any(|b| b.body.iter().any(|(_, i, _)| is_load(i)));
    let needs_store = tr
        .blocks
        .iter()
        .any(|b| b.body.iter().any(|(_, i, _)| is_store(i)));

    let isa = cb::host_isa();
    let ptr = isa.pointer_type();
    let mut ctx = Context::new();
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(types::I64));
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let mut fbctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        let header = b.create_block();
        // One CLIF block per trace block (its straight-line body entry).
        let bodyblk: Vec<ClifBlock> = tr.blocks.iter().map(|_| b.create_block()).collect();
        let pc_to_blk = |pc: u64| -> Option<ClifBlock> {
            if pc == tr.head_pc {
                return Some(header);
            }
            tr.blocks
                .iter()
                .position(|x| x.start_pc == pc)
                .map(|i| bodyblk[i])
        };

        let xr: [Variable; 32] = std::array::from_fn(|i| Variable::from_u32(i as u32));
        let retired = Variable::from_u32(32);
        let iters = Variable::from_u32(33);
        for &v in &xr {
            b.declare_var(v, types::I64);
        }
        b.declare_var(retired, types::I64);
        b.declare_var(iters, types::I64);

        // Entry: load regs + windows once, seed retired/iters, enter loop.
        b.switch_to_block(entry);
        b.seal_block(entry);
        let cpu = b.block_params(entry)[0];
        let mem = b.block_params(entry)[1];
        let iteration_budget = b.block_params(entry)[2];
        for r in 1..32u8 {
            let v = b
                .ins()
                .load(types::I64, MemFlags::trusted(), cpu, cb::xreg_off(r));
            b.def_var(xr[r as usize], v);
        }
        let z = b.ins().iconst(types::I64, 0);
        b.def_var(retired, z);
        b.def_var(iters, iteration_budget);
        let load_win = needs_load.then(|| {
            (
                b.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_base_off(),
                ),
                b.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_size_off(),
                ),
                b.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_host_off(),
                ),
            )
        });
        let store_win = needs_store.then(|| {
            (
                b.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_base_off(),
                ),
                b.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_size_off(),
                ),
                b.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_host_off(),
                ),
            )
        });
        b.ins().jump(header, &[]);

        let mut t = T {
            b,
            cpu,
            xr,
            retired,
            iters,
            load_win,
            store_win,
            hoisted_load_bases: 0,
            hoisted_store_bases: 0,
        };

        // Loop header: budget check, then fall into the first trace block.
        t.b.switch_to_block(header);
        let it = t.b.use_var(t.iters);
        let spent = t.b.ins().icmp_imm(IntCC::Equal, it, 0);
        let budget_exit = t.b.create_block();
        let run = t.b.create_block();
        t.b.ins().brif(spent, budget_exit, &[], run, &[]);
        t.b.seal_block(run);
        // budget_exit: clean return at head so the run loop re-checks limits.
        t.side_exit(budget_exit, ExitPc::Const(tr.head_pc), 0, STOP_NEXT_BLOCK);
        t.b.switch_to_block(run);
        let dec = t.b.ins().iadd_imm(it, -1);
        t.b.def_var(t.iters, dec);
        t.b.ins().jump(bodyblk[0], &[]);

        // Each trace block: straight-line body (mem checked) → bump retired
        // → guarded terminator.
        for (i, blk) in tr.blocks.iter().enumerate() {
            t.b.switch_to_block(bodyblk[i]);
            let mut partial: u32 = 0;
            for &(pc, instr, len) in &blk.body {
                emit_body_instr(&mut t, instr, pc, partial);
                partial += if len == 8 { 2 } else { 1 };
            }
            let cur = t.b.use_var(t.retired);
            let bumped = t.b.ins().iadd_imm(cur, i64::from(blk.instr_count));
            t.b.def_var(t.retired, bumped);

            let succ = blk.term.recorded_succ();
            let cont = pc_to_blk(succ)?;
            match blk.term {
                TraceTerm::Jump {
                    link_reg, link_pc, ..
                } => {
                    if link_reg != 0 {
                        let v = t.b.ins().iconst(types::I64, link_pc as i64);
                        t.wr(link_reg, v);
                    }
                    t.b.ins().jump(cont, &[]);
                }
                TraceTerm::Branch {
                    cond,
                    rs1,
                    rs2,
                    taken_pc,
                    fall_pc,
                    recorded_taken,
                } => {
                    let cc = cb::cond_cc(cond).expect("checked");
                    let l = t.rd(rs1);
                    let r = t.rd(rs2);
                    let c = t.b.ins().icmp(cc, l, r);
                    let other_pc = if recorded_taken { fall_pc } else { taken_pc };
                    let exit = t.b.create_block();
                    if recorded_taken {
                        t.b.ins().brif(c, cont, &[], exit, &[]);
                    } else {
                        t.b.ins().brif(c, exit, &[], cont, &[]);
                    }
                    t.side_exit(exit, ExitPc::Const(other_pc), 0, TRACE_EXIT_BRANCH);
                }
                TraceTerm::Indirect {
                    rs1,
                    imm,
                    link_reg,
                    link_pc,
                    recorded_target,
                } => {
                    let base = t.rd(rs1);
                    let raw = t.b.ins().iadd_imm(base, imm);
                    let tgt = t.b.ins().band_imm(raw, -2);
                    if link_reg != 0 {
                        let v = t.b.ins().iconst(types::I64, link_pc as i64);
                        t.wr(link_reg, v);
                    }
                    let hit =
                        t.b.ins()
                            .icmp_imm(IntCC::Equal, tgt, recorded_target as i64);
                    let exit = t.b.create_block();
                    t.b.ins().brif(hit, cont, &[], exit, &[]);
                    // Mispredicted indirect: resume at the computed target.
                    t.side_exit(exit, ExitPc::Val(tgt), 0, TRACE_EXIT_INDIRECT);
                }
            }
        }

        // All predecessors of `header` (entry + the loop back-edges) now
        // exist; seal it so the register phis resolve.
        t.b.seal_block(header);
        for &blk in &bodyblk {
            t.b.seal_block(blk);
        }
        t.b.finalize();
    }

    let mut ctrl = cranelift_codegen::control::ControlPlane::default();
    let compiled = match ctx.compile(&*isa, &mut ctrl) {
        Ok(c) => c,
        Err(e) => {
            if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
                eprintln!("trace compile error: {e:?}");
            }
            return None;
        }
    };
    if !compiled.buffer.relocs().is_empty() {
        if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
            eprintln!(
                "trace has {} relocs, bailing",
                compiled.buffer.relocs().len()
            );
        }
        return None;
    }
    Some(CompiledBlock {
        start_pc: tr.head_pc,
        end_pc: tr.head_pc,
        bytes: compiled.code_buffer().to_vec(),
        instr_count: 0, // the trace maintains cpu.instret itself
        link_sites: Vec::new(),
        linked_entry_offset: None,
    })
}

/// [`compile_region_with_memory_hoist`] without hoisting.
#[must_use]
pub fn compile_region(region: &RecordedRegion) -> Option<CompiledBlock> {
    compile_region_with_memory_hoist(region, false)
}

/// Compile a recorded region.
///
/// Unlike [`compile_trace`], both successors of a branch and several
/// indirect targets may stay in compiled code; only edges that leave the
/// region exit. The third entry argument is the number of passes through
/// `head_pc` the code may start; when it reaches 0 at the head the code
/// returns [`STOP_NEXT_BLOCK`] with `cpu.pc = head_pc`. It is not an
/// instruction count (see the module documentation).
///
/// With `memory_hoist`, accesses whose base register no block writes are
/// bounds-checked once at entry instead of at every execution, and a
/// single-block counted pointer loop has its first and last addresses
/// checked at entry. If an entry check fails, the code returns
/// [`STOP_UNSUPPORTED`] at `head_pc` before any instruction retires.
///
/// Returns `None` if `blocks` is empty, no block starts at `head_pc`, a
/// body contains an instruction rejected by [`body_supported`], a branch
/// condition is unsupported, or Cranelift fails or emits code that needs
/// relocations. Setting `RISKY_REGION_DUMP` prints the region to stderr.
#[must_use]
pub fn compile_region_with_memory_hoist(
    region: &RecordedRegion,
    memory_hoist: bool,
) -> Option<CompiledBlock> {
    if std::env::var_os("RISKY_REGION_DUMP").is_some() {
        eprintln!("recorded region: {region:#?}");
    }
    if region.blocks.is_empty()
        || !region
            .blocks
            .iter()
            .any(|block| block.start_pc == region.head_pc)
    {
        return None;
    }
    for block in &region.blocks {
        if block
            .body
            .iter()
            .any(|(_, instr, _)| !cb::direct_supported(instr))
        {
            return None;
        }
        if let RegionTerm::Branch { cond, .. } = block.term {
            cb::cond_cc(cond)?;
        }
    }

    let needs_load = region
        .blocks
        .iter()
        .any(|block| block.body.iter().any(|(_, instr, _)| is_load(instr)));
    let needs_store = region
        .blocks
        .iter()
        .any(|block| block.body.iter().any(|(_, instr, _)| is_store(instr)));
    let hoist = if memory_hoist {
        memory_hoist_plan(region)
    } else {
        MemoryHoistPlan::default()
    };

    let isa = cb::host_isa();
    let ptr = isa.pointer_type();
    let mut ctx = Context::new();
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(types::I64));
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let mut fbctx = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fbctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        let header = builder.create_block();
        let body_blocks: Vec<ClifBlock> = region
            .blocks
            .iter()
            .map(|_| builder.create_block())
            .collect();
        let by_pc: std::collections::HashMap<u64, usize> = region
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.start_pc, index))
            .collect();
        let internal = |pc: u64| -> Option<ClifBlock> {
            if pc == region.head_pc {
                Some(header)
            } else {
                by_pc.get(&pc).map(|&index| body_blocks[index])
            }
        };

        let xr: [Variable; 32] = std::array::from_fn(|index| Variable::from_u32(index as u32));
        let retired = Variable::from_u32(32);
        let iters = Variable::from_u32(33);
        for &var in &xr {
            builder.declare_var(var, types::I64);
        }
        builder.declare_var(retired, types::I64);
        builder.declare_var(iters, types::I64);

        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let cpu = builder.block_params(entry)[0];
        let mem = builder.block_params(entry)[1];
        let iteration_budget = builder.block_params(entry)[2];
        for reg in 1..32u8 {
            let value = builder
                .ins()
                .load(types::I64, MemFlags::trusted(), cpu, cb::xreg_off(reg));
            builder.def_var(xr[reg as usize], value);
        }
        let zero = builder.ins().iconst(types::I64, 0);
        builder.def_var(retired, zero);
        builder.def_var(iters, iteration_budget);
        let load_win = needs_load.then(|| {
            (
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_base_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_size_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_load_host_off(),
                ),
            )
        });
        let store_win = needs_store.then(|| {
            (
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_base_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_size_off(),
                ),
                builder.ins().load(
                    types::I64,
                    MemFlags::trusted(),
                    mem,
                    cb::arena_store_host_off(),
                ),
            )
        });
        let mut translator = T {
            b: builder,
            cpu,
            xr,
            retired,
            iters,
            load_win,
            store_win,
            hoisted_load_bases: hoist.load_bases,
            hoisted_store_bases: hoist.store_bases,
        };
        translator.guard_invariant_accesses(
            region.head_pc,
            &hoist.accesses,
            &hoist.induction_accesses,
            header,
        );

        translator.b.switch_to_block(header);
        let remaining = translator.b.use_var(translator.iters);
        let spent = translator.b.ins().icmp_imm(IntCC::Equal, remaining, 0);
        let budget_exit = translator.b.create_block();
        let run = translator.b.create_block();
        translator.b.ins().brif(spent, budget_exit, &[], run, &[]);
        translator.b.seal_block(run);
        translator.side_exit(
            budget_exit,
            ExitPc::Const(region.head_pc),
            0,
            STOP_NEXT_BLOCK,
        );
        translator.b.switch_to_block(run);
        let decremented = translator.b.ins().iadd_imm(remaining, -1);
        translator.b.def_var(translator.iters, decremented);
        let head_index = *by_pc.get(&region.head_pc)?;
        translator.b.ins().jump(body_blocks[head_index], &[]);

        for (index, block) in region.blocks.iter().enumerate() {
            translator.b.switch_to_block(body_blocks[index]);
            let mut partial = 0u32;
            for &(pc, instr, len) in &block.body {
                emit_body_instr(&mut translator, instr, pc, partial);
                partial += if len == 8 { 2 } else { 1 };
            }
            let current = translator.b.use_var(translator.retired);
            let bumped = translator
                .b
                .ins()
                .iadd_imm(current, i64::from(block.instr_count));
            translator.b.def_var(translator.retired, bumped);

            match &block.term {
                RegionTerm::Jump {
                    target_pc,
                    link_reg,
                    link_pc,
                } => {
                    if *link_reg != 0 {
                        let link = translator.b.ins().iconst(types::I64, *link_pc as i64);
                        translator.wr(*link_reg, link);
                    }
                    if let Some(target) = internal(*target_pc) {
                        translator.b.ins().jump(target, &[]);
                    } else {
                        let exit = translator.b.create_block();
                        translator.b.ins().jump(exit, &[]);
                        translator.side_exit(exit, ExitPc::Const(*target_pc), 0, TRACE_EXIT_BRANCH);
                    }
                }
                RegionTerm::Branch {
                    cond,
                    rs1,
                    rs2,
                    taken_pc,
                    fall_pc,
                } => {
                    let left = translator.rd(*rs1);
                    let right = translator.rd(*rs2);
                    let condition = translator.b.ins().icmp(
                        cb::cond_cc(*cond).expect("validated"),
                        left,
                        right,
                    );
                    let taken = internal(*taken_pc);
                    let fall = internal(*fall_pc);
                    match (taken, fall) {
                        (Some(taken), Some(fall)) => {
                            translator.b.ins().brif(condition, taken, &[], fall, &[]);
                        }
                        (Some(taken), None) => {
                            let exit = translator.b.create_block();
                            translator.b.ins().brif(condition, taken, &[], exit, &[]);
                            translator.side_exit(
                                exit,
                                ExitPc::Const(*fall_pc),
                                0,
                                TRACE_EXIT_BRANCH,
                            );
                        }
                        (None, Some(fall)) => {
                            let exit = translator.b.create_block();
                            translator.b.ins().brif(condition, exit, &[], fall, &[]);
                            translator.side_exit(
                                exit,
                                ExitPc::Const(*taken_pc),
                                0,
                                TRACE_EXIT_BRANCH,
                            );
                        }
                        (None, None) => {
                            let taken_exit = translator.b.create_block();
                            let fall_exit = translator.b.create_block();
                            translator
                                .b
                                .ins()
                                .brif(condition, taken_exit, &[], fall_exit, &[]);
                            translator.side_exit(
                                taken_exit,
                                ExitPc::Const(*taken_pc),
                                0,
                                TRACE_EXIT_BRANCH,
                            );
                            translator.side_exit(
                                fall_exit,
                                ExitPc::Const(*fall_pc),
                                0,
                                TRACE_EXIT_BRANCH,
                            );
                        }
                    }
                }
                RegionTerm::Indirect {
                    rs1,
                    imm,
                    link_reg,
                    link_pc,
                    targets,
                } => {
                    let base = translator.rd(*rs1);
                    let raw = translator.b.ins().iadd_imm(base, *imm);
                    let target_value = translator.b.ins().band_imm(raw, -2);
                    if *link_reg != 0 {
                        let link = translator.b.ins().iconst(types::I64, *link_pc as i64);
                        translator.wr(*link_reg, link);
                    }
                    let internal_targets: Vec<_> = targets
                        .iter()
                        .filter_map(|&pc| internal(pc).map(|block| (pc, block)))
                        .collect();
                    if internal_targets.is_empty() {
                        let exit = translator.b.create_block();
                        translator.b.ins().jump(exit, &[]);
                        translator.side_exit(
                            exit,
                            ExitPc::Val(target_value),
                            0,
                            TRACE_EXIT_INDIRECT,
                        );
                    } else {
                        for (target_index, &(target_pc, target_block)) in
                            internal_targets.iter().enumerate()
                        {
                            let hit = translator.b.ins().icmp_imm(
                                IntCC::Equal,
                                target_value,
                                target_pc as i64,
                            );
                            let miss = translator.b.create_block();
                            translator.b.ins().brif(hit, target_block, &[], miss, &[]);
                            if target_index + 1 == internal_targets.len() {
                                translator.side_exit(
                                    miss,
                                    ExitPc::Val(target_value),
                                    0,
                                    TRACE_EXIT_INDIRECT,
                                );
                            } else {
                                translator.b.switch_to_block(miss);
                            }
                        }
                    }
                }
            }
        }

        translator.b.seal_block(header);
        for &block in &body_blocks {
            translator.b.seal_block(block);
        }
        translator.b.finalize();
    }

    let mut control = cranelift_codegen::control::ControlPlane::default();
    let compiled = match ctx.compile(&*isa, &mut control) {
        Ok(code) => code,
        Err(error) => {
            if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
                eprintln!("region compile error: {error:?}");
            }
            return None;
        }
    };
    if !compiled.buffer.relocs().is_empty() {
        return None;
    }
    let result = CompiledBlock {
        start_pc: region.head_pc,
        end_pc: region.head_pc,
        bytes: compiled.code_buffer().to_vec(),
        instr_count: 0,
        link_sites: Vec::new(),
        linked_entry_offset: None,
    };
    let hoisted_accesses = hoist.accesses.len() + hoist.induction_accesses.len();
    if memory_hoist && hoisted_accesses != 0 {
        note_memory_hoist(
            u64::from((hoist.load_bases | hoist.store_bases).count_ones()),
            hoisted_accesses as u64,
        );
    }
    Some(result)
}

fn is_load(i: &Instr) -> bool {
    matches!(
        i,
        Instr::Lb { .. }
            | Instr::Lbu { .. }
            | Instr::Lh { .. }
            | Instr::Lhu { .. }
            | Instr::Lw { .. }
            | Instr::Lwu { .. }
            | Instr::Ld { .. }
    )
}
fn is_store(i: &Instr) -> bool {
    matches!(
        i,
        Instr::Sb { .. } | Instr::Sh { .. } | Instr::Sw { .. } | Instr::Sd { .. }
    )
}

/// Translate one straight-line body instruction into the trace function.
/// `partial` is the retired count within this block *before* this instr —
/// used to make a memory fault's instret exact.
fn emit_body_instr(t: &mut T, i: Instr, pc: u64, partial: u32) {
    use Instr as I;
    match i {
        I::Lui { rd, imm } | I::FusedLuiAddi { rd, imm } => {
            let v = t.b.ins().iconst(types::I64, imm);
            t.wr(rd, v);
        }
        I::Auipc { rd, imm } | I::FusedAuipcAddi { rd, imm } => {
            let v =
                t.b.ins()
                    .iconst(types::I64, pc.wrapping_add(imm as u64) as i64);
            t.wr(rd, v);
        }
        I::FusedZext32 { rd, rs1 } => {
            let a = t.rd(rs1);
            let lo = t.b.ins().ireduce(types::I32, a);
            let v = t.b.ins().uextend(types::I64, lo);
            t.wr(rd, v);
        }
        I::FusedSext32 { rd, rs1 } => {
            let a = t.rd(rs1);
            let v = t.sext_w(a);
            t.wr(rd, v);
        }
        I::Addi { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let v = t.b.ins().iadd_imm(a, imm);
            t.wr(rd, v);
        }
        I::Addiw { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let s = t.b.ins().iadd_imm(a, imm);
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Andi { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let v = t.b.ins().band_imm(a, imm);
            t.wr(rd, v);
        }
        I::Ori { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let v = t.b.ins().bor_imm(a, imm);
            t.wr(rd, v);
        }
        I::Xori { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let v = t.b.ins().bxor_imm(a, imm);
            t.wr(rd, v);
        }
        I::Slti { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let c = t.b.ins().icmp_imm(IntCC::SignedLessThan, a, imm);
            let v = t.b.ins().uextend(types::I64, c);
            t.wr(rd, v);
        }
        I::Sltiu { rd, rs1, imm } => {
            let a = t.rd(rs1);
            let c = t.b.ins().icmp_imm(IntCC::UnsignedLessThan, a, imm);
            let v = t.b.ins().uextend(types::I64, c);
            t.wr(rd, v);
        }
        I::Slli { rd, rs1, shamt } => {
            let a = t.rd(rs1);
            let v = t.b.ins().ishl_imm(a, i64::from(shamt));
            t.wr(rd, v);
        }
        I::Srli { rd, rs1, shamt } => {
            let a = t.rd(rs1);
            let v = t.b.ins().ushr_imm(a, i64::from(shamt));
            t.wr(rd, v);
        }
        I::Srai { rd, rs1, shamt } => {
            let a = t.rd(rs1);
            let v = t.b.ins().sshr_imm(a, i64::from(shamt));
            t.wr(rd, v);
        }
        I::Slliw { rd, rs1, shamt } => {
            let a = t.rd(rs1);
            let s = t.b.ins().ishl_imm(a, i64::from(shamt & 31));
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Srliw { rd, rs1, shamt } => {
            let a = t.rd(rs1);
            let a32 = t.b.ins().ireduce(types::I32, a);
            let lo = t.b.ins().uextend(types::I64, a32);
            let s = t.b.ins().ushr_imm(lo, i64::from(shamt & 31));
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Sraiw { rd, rs1, shamt } => {
            let a = t.rd(rs1);
            let lo32 = t.b.ins().ireduce(types::I32, a);
            let r = t.b.ins().sshr_imm(lo32, i64::from(shamt & 31));
            let v = t.b.ins().sextend(types::I64, r);
            t.wr(rd, v);
        }
        I::Add { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = t.b.ins().iadd(a, c);
            t.wr(rd, v);
        }
        I::Sub { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = t.b.ins().isub(a, c);
            t.wr(rd, v);
        }
        I::And { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = t.b.ins().band(a, c);
            t.wr(rd, v);
        }
        I::Or { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = t.b.ins().bor(a, c);
            t.wr(rd, v);
        }
        I::Xor { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = t.b.ins().bxor(a, c);
            t.wr(rd, v);
        }
        I::Sll { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let m = t.b.ins().band_imm(c, 63);
            let v = t.b.ins().ishl(a, m);
            t.wr(rd, v);
        }
        I::Srl { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let m = t.b.ins().band_imm(c, 63);
            let v = t.b.ins().ushr(a, m);
            t.wr(rd, v);
        }
        I::Sra { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let m = t.b.ins().band_imm(c, 63);
            let v = t.b.ins().sshr(a, m);
            t.wr(rd, v);
        }
        I::Slt { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let cmp = t.b.ins().icmp(IntCC::SignedLessThan, a, c);
            let v = t.b.ins().uextend(types::I64, cmp);
            t.wr(rd, v);
        }
        I::Sltu { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let cmp = t.b.ins().icmp(IntCC::UnsignedLessThan, a, c);
            let v = t.b.ins().uextend(types::I64, cmp);
            t.wr(rd, v);
        }
        I::Addw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let s = t.b.ins().iadd(a, c);
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Subw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let s = t.b.ins().isub(a, c);
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Sllw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let m = t.b.ins().band_imm(c, 31);
            let s = t.b.ins().ishl(a, m);
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Srlw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a32 = t.b.ins().ireduce(types::I32, a);
            let lo = t.b.ins().uextend(types::I64, a32);
            let m = t.b.ins().band_imm(c, 31);
            let s = t.b.ins().ushr(lo, m);
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Sraw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let lo32 = t.b.ins().ireduce(types::I32, a);
            let bm = t.b.ins().band_imm(c, 31);
            let m32 = t.b.ins().ireduce(types::I32, bm);
            let r = t.b.ins().sshr(lo32, m32);
            let v = t.b.ins().sextend(types::I64, r);
            t.wr(rd, v);
        }
        I::Mul { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = t.b.ins().imul(a, c);
            t.wr(rd, v);
        }
        I::Mulw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let s = t.b.ins().imul(a, c);
            let v = t.sext_w(s);
            t.wr(rd, v);
        }
        I::Mulh { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a = t.b.ins().sextend(types::I128, a);
            let c = t.b.ins().sextend(types::I128, c);
            let p = t.b.ins().imul(a, c);
            let hi = t.b.ins().sshr_imm(p, 64);
            let v = t.b.ins().ireduce(types::I64, hi);
            t.wr(rd, v);
        }
        I::Mulhu { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a = t.b.ins().uextend(types::I128, a);
            let c = t.b.ins().uextend(types::I128, c);
            let p = t.b.ins().imul(a, c);
            let hi = t.b.ins().ushr_imm(p, 64);
            let v = t.b.ins().ireduce(types::I64, hi);
            t.wr(rd, v);
        }
        I::Mulhsu { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a = t.b.ins().sextend(types::I128, a);
            let c = t.b.ins().uextend(types::I128, c);
            let p = t.b.ins().imul(a, c);
            let hi = t.b.ins().sshr_imm(p, 64);
            let v = t.b.ins().ireduce(types::I64, hi);
            t.wr(rd, v);
        }
        I::Div { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = cb::cl_safe_div(&mut t.b, a, c, true);
            t.wr(rd, v);
        }
        I::Divu { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = cb::cl_safe_div(&mut t.b, a, c, false);
            t.wr(rd, v);
        }
        I::Rem { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = cb::cl_safe_rem(&mut t.b, a, c, true);
            t.wr(rd, v);
        }
        I::Remu { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let v = cb::cl_safe_rem(&mut t.b, a, c, false);
            t.wr(rd, v);
        }
        I::Divw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a32 = t.b.ins().ireduce(types::I32, a);
            let a = t.b.ins().sextend(types::I64, a32);
            let c32 = t.b.ins().ireduce(types::I32, c);
            let c = t.b.ins().sextend(types::I64, c32);
            let r = cb::cl_safe_div(&mut t.b, a, c, true);
            let v = t.sext_w(r);
            t.wr(rd, v);
        }
        I::Divuw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a32 = t.b.ins().ireduce(types::I32, a);
            let a = t.b.ins().uextend(types::I64, a32);
            let c32 = t.b.ins().ireduce(types::I32, c);
            let c = t.b.ins().uextend(types::I64, c32);
            let r = cb::cl_safe_div(&mut t.b, a, c, false);
            let v = t.sext_w(r);
            t.wr(rd, v);
        }
        I::Remw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a32 = t.b.ins().ireduce(types::I32, a);
            let a = t.b.ins().sextend(types::I64, a32);
            let c32 = t.b.ins().ireduce(types::I32, c);
            let c = t.b.ins().sextend(types::I64, c32);
            let r = cb::cl_safe_rem(&mut t.b, a, c, true);
            let v = t.sext_w(r);
            t.wr(rd, v);
        }
        I::Remuw { rd, rs1, rs2 } => {
            let (a, c) = (t.rd(rs1), t.rd(rs2));
            let a32 = t.b.ins().ireduce(types::I32, a);
            let a = t.b.ins().uextend(types::I64, a32);
            let c32 = t.b.ins().ireduce(types::I32, c);
            let c = t.b.ins().uextend(types::I64, c32);
            let r = cb::cl_safe_rem(&mut t.b, a, c, false);
            let v = t.sext_w(r);
            t.wr(rd, v);
        }
        I::Lb { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 1, w, pc, partial, MemoryKind::Load);
            let x = t.b.ins().load(types::I8, MemFlags::trusted(), p, 0);
            let v = t.b.ins().sextend(types::I64, x);
            t.wr(rd, v);
        }
        I::Lbu { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 1, w, pc, partial, MemoryKind::Load);
            let x = t.b.ins().load(types::I8, MemFlags::trusted(), p, 0);
            let v = t.b.ins().uextend(types::I64, x);
            t.wr(rd, v);
        }
        I::Lh { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 2, w, pc, partial, MemoryKind::Load);
            let x = t.b.ins().load(types::I16, MemFlags::trusted(), p, 0);
            let v = t.b.ins().sextend(types::I64, x);
            t.wr(rd, v);
        }
        I::Lhu { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 2, w, pc, partial, MemoryKind::Load);
            let x = t.b.ins().load(types::I16, MemFlags::trusted(), p, 0);
            let v = t.b.ins().uextend(types::I64, x);
            t.wr(rd, v);
        }
        I::Lw { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 4, w, pc, partial, MemoryKind::Load);
            let x = t.b.ins().load(types::I32, MemFlags::trusted(), p, 0);
            let v = t.b.ins().sextend(types::I64, x);
            t.wr(rd, v);
        }
        I::Lwu { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 4, w, pc, partial, MemoryKind::Load);
            let x = t.b.ins().load(types::I32, MemFlags::trusted(), p, 0);
            let v = t.b.ins().uextend(types::I64, x);
            t.wr(rd, v);
        }
        I::Ld { rd, rs1, imm } => {
            let w = t.load_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 8, w, pc, partial, MemoryKind::Load);
            let v = t.b.ins().load(types::I64, MemFlags::trusted(), p, 0);
            t.wr(rd, v);
        }
        I::Sb { rs1, rs2, imm } => {
            let w = t.store_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 1, w, pc, partial, MemoryKind::Store);
            let x = t.rd(rs2);
            let x8 = t.b.ins().ireduce(types::I8, x);
            t.b.ins().store(MemFlags::trusted(), x8, p, 0);
        }
        I::Sh { rs1, rs2, imm } => {
            let w = t.store_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 2, w, pc, partial, MemoryKind::Store);
            let x = t.rd(rs2);
            let x16 = t.b.ins().ireduce(types::I16, x);
            t.b.ins().store(MemFlags::trusted(), x16, p, 0);
        }
        I::Sw { rs1, rs2, imm } => {
            let w = t.store_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 4, w, pc, partial, MemoryKind::Store);
            let x = t.rd(rs2);
            let x32 = t.b.ins().ireduce(types::I32, x);
            t.b.ins().store(MemFlags::trusted(), x32, p, 0);
        }
        I::Sd { rs1, rs2, imm } => {
            let w = t.store_win.expect("scanned");
            let p = t.checked_addr(rs1, imm, 8, w, pc, partial, MemoryKind::Store);
            let x = t.rd(rs2);
            t.b.ins().store(MemFlags::trusted(), x, p, 0);
        }
        I::Fence | I::FenceI => {}
        other => unreachable!("body_supported pre-validated: {other:?}"),
    }
}
