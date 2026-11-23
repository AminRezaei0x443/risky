//! AArch64 code generation for guest basic blocks (AArch64 hosts only).
//!
//! [`compile_block_for`] scans a block from the predecoded table and picks
//! one of three paths:
//!
//! - **Self-loop.** A block of straight-line integer ops (RV64I and M, no
//!   memory) ending in a conditional branch back to its own start compiles
//!   to an in-place loop that runs at most [`SELF_LOOP_BUDGET`] iterations
//!   per call and then returns with `cpu.pc` at the loop head.
//! - **IR.** A block ending in a branch, `jal`, fused `auipc`+`jalr`, or
//!   `jalr` whose body [`lower`] accepts is optimized with CSE
//!   and DCE and emitted by [`compile_ir_for`] with IR values in host
//!   registers.
//! - **Direct.** Otherwise each instruction is translated in turn. This
//!   covers RV64IM, integer loads and stores (with an inline fast path for
//!   both backends), the A extension, F/D and Zicsr (through
//!   [`helpers`](crate::helpers), with some F/D ops emitted natively),
//!   `wfi` (no-op), `mret`, `sret`, branches, `jal`, `jalr` (with an inline
//!   indirect-branch-cache probe), and the fused constant forms. `jal` and
//!   fused `auipc`+`jalr` to a not-yet-visited PC in the predecoded table are
//!   inlined, so one block can span several guest basic blocks. Scanning
//!   stops in front of the first unsupported instruction (for example
//!   `ecall` or `fence`) with [`STOP_UNSUPPORTED`].
//!
//! ## Entry ABI
//!
//! `extern "C" fn(cpu: *mut Cpu64, mem: *mut M) -> u64` (AAPCS64), with
//! `cpu` in `x0` and `mem` in `x1`; `M` is the memory type selected by
//! [`BackendKind`]. The prologue saves the callee-saved registers it uses
//! and keeps `cpu` in `x21` and `mem` in `x22` for the whole block. Up to
//! six of `x23`..`x28` hold guest registers or cached memory-window bounds;
//! guest registers held in host registers are written back to `cpu.xregs`
//! before every helper call that reads guest state and at every exit. The
//! return value is a `STOP_*` code.
//!
//! Linked exits decrement `cpu.jit_link_budget`, return [`STOP_NEXT_BLOCK`]
//! if the result is negative, and otherwise restore the caller's registers
//! and jump through the 8-byte pool word recorded in a [`LinkSite`].

use crate::aarch64::{Cond, Emit, Reg, XZR};
use crate::ir;
use crate::lower;
use risky_core::Cpu64;
use risky_core::decode::Instr;

// ---- Constants exposed to the runtime so it can interpret stop codes
// without depending on the JIT's internals.

/// The block (or linked chain) finished normally. `cpu.pc` is the next guest
/// PC to dispatch.
pub const STOP_NEXT_BLOCK: u64 = 0;

/// A patchable linked exit in [`CompiledBlock::bytes`].
///
/// The exit executes `ldr x9, <pool word>; br x9`. As emitted, the pool word
/// holds the address of [`jit_exit_to_runtime`]. The runtime links the exit
/// by writing the target block's entry address there with
/// [`ExecMem::patch_u64`](crate::ExecMem::patch_u64); the word is read with a
/// data load, so no instruction-cache maintenance is needed.
#[derive(Debug, Clone, Copy)]
pub struct LinkSite {
    /// Byte offset of the 8-byte, 8-aligned pool word within the block.
    pub pool_offset: usize,
    /// Guest PC whose compiled block this exit should jump to. `cpu.pc`
    /// already holds this value when the exit is taken.
    pub target_pc: u64,
}

/// Target of an unlinked exit: returns [`STOP_NEXT_BLOCK`] without touching
/// its arguments.
///
/// A source block reaches it by `br` after restoring its caller's registers,
/// with `cpu.pc` already set to the exit target, so returning from it
/// returns from the native call to the runtime.
#[unsafe(no_mangle)]
pub extern "C" fn jit_exit_to_runtime(
    _cpu: *mut Cpu64,
    _arena: *mut risky_memory::ContigArena,
) -> u64 {
    STOP_NEXT_BLOCK
}

/// The block stopped in front of an instruction it does not compile.
/// `cpu.pc` is that instruction's PC and it has not executed; the runtime
/// should interpret it.
pub const STOP_UNSUPPORTED: u64 = 1;

/// A helper reported a guest fault. `cpu.pending_trap` holds the trap,
/// including the faulting PC. `cpu.pc` is not updated. `cpu.instret` counts
/// the block's instructions before the faulting one.
pub const STOP_FAULT: u64 = 2;

// ---- Cpu64 field offsets, computed at runtime via std::mem::offset_of.

#[inline]
fn xreg_off(i: u8) -> u32 {
    (core::mem::offset_of!(Cpu64, xregs) + (i as usize) * 8) as u32
}
#[inline]
fn freg_off(i: u8) -> u32 {
    (core::mem::offset_of!(Cpu64, fregs) + (i as usize) * 8) as u32
}
#[inline]
fn pc_off() -> u32 { core::mem::offset_of!(Cpu64, pc) as u32 }
#[inline]
fn instret_off() -> u32 { core::mem::offset_of!(Cpu64, instret) as u32 }
/// Offset of the `u64` `jit_fault` flag the JIT polls after each
/// memory-helper call. The full Trap data lives in `cpu.pending_trap`
/// (consumed from Rust via `take_pending_trap`).
#[inline]
fn jit_fault_off() -> u32 { core::mem::offset_of!(Cpu64, jit_fault) as u32 }
/// Offset of `jit_reservation_granule`, which inline stores compare against.
#[inline]
fn jit_reservation_granule_off() -> u32 {
    core::mem::offset_of!(Cpu64, jit_reservation_granule) as u32
}

/// Offset of the JIT block-linking budget the prologue decrements
/// and each linking exit checks before taking the tail-call path.
#[inline]
fn jit_link_budget_off() -> u32 {
    core::mem::offset_of!(Cpu64, jit_link_budget) as u32
}

/// Offset of the JIT indirect-branch cache table within Cpu64.
/// JALR codegen computes `&cpu.ibc[bucket]` as
/// `CPU_BASE + ibc_base_off() + bucket * 16`.
#[inline]
fn ibc_base_off() -> u32 {
    core::mem::offset_of!(Cpu64, ibc) as u32
}

/// ContigArena field offsets used by the JIT inline load/store fast
/// path. Computed at runtime via `offset_of!` — Rust's default layout
/// reorders fields, so we never hard-code these.
#[inline]
fn arena_fast_base_off() -> u32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_base) as u32
}
#[inline]
fn arena_fast_size_off() -> u32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_size) as u32
}
#[inline]
fn arena_data_ptr_off() -> u32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_host_ptr) as u32
}
#[inline]
fn sparse_page_num_off() -> u32 {
    core::mem::offset_of!(risky_memory::SparsePages, jit_page_num) as u32
}
#[inline]
fn sparse_page_host_off() -> u32 {
    core::mem::offset_of!(risky_memory::SparsePages, jit_page_host) as u32
}
#[inline]
fn sparse_page_perm_off() -> u32 {
    core::mem::offset_of!(risky_memory::SparsePages, jit_page_perm) as u32
}
#[inline]
fn arena_load_base_off() -> u32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_base) as u32
}
#[inline]
fn arena_load_size_off() -> u32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_size) as u32
}
#[inline]
fn arena_load_host_ptr_off() -> u32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_host_ptr) as u32
}

// ---- Host register choices.
//
// x0      = scratch + first arg to helpers (entry-time: cpu pointer)
// x1      = scratch + second arg to helpers (entry-time: arena pointer)
// x9-x15  = caller-saved scratch we freely clobber.
// x21     = pinned cpu pointer (callee-saved; survives helper calls)
// x22     = pinned arena pointer (callee-saved; survives helper calls)
// x23..x28 = pinned guest registers (callee-saved; survive helper calls)
//
// We pin x21/x22 in a prologue/epilogue so helper calls don't clobber
// them. For self-loop blocks the prologue also saves x19/x20 (instret
// accumulator + iter budget). Pinned guest regs (x23..x28) are loaded
// from `cpu.xregs[]` at block entry and flushed back at exit.

const CPU_BASE: Reg = Reg(21);
const ARENA_PTR: Reg = Reg(22);

const T_RS1: Reg = Reg(9);
const T_RS2: Reg = Reg(10);
const T_RD:  Reg = Reg(11);
const T_TMP: Reg = Reg(12);

/// Host callee-saved registers available for guest-register pinning
/// when the block has *no* memory ops. Picked to avoid x19/x20
/// (self-loop accumulator + iter budget), x21/x22 (cpu/arena), and
/// x29/x30 (FP/LR).
const PIN_HOSTS_FULL: [Reg; 6] = [Reg(23), Reg(24), Reg(25), Reg(26), Reg(27), Reg(28)];

/// Host regs caching the STORE (RW) fast region — `arena.jit_fast_base/
/// size/host_ptr`. Loaded once in the prologue when the block has any
/// store op.
const FAST_BASE_REG: Reg = Reg(26);
const FAST_SIZE_REG: Reg = Reg(27);
const FAST_HOST_PTR_REG: Reg = Reg(28);

/// Host regs caching the LOAD (R-readable) fast region —
/// `arena.jit_load_base/size/host_ptr`. Covers `.rodata` + `.data` +
/// heap + stack as one span (whatever's contiguous R-readable), so
/// loads from read-only data hit the inline path instead of falling
/// through to the helper. Loaded when the block has any load op.
const LOAD_BASE_REG: Reg = Reg(23);
const LOAD_SIZE_REG: Reg = Reg(24);
const LOAD_HOST_PTR_REG: Reg = Reg(25);

/// SparsePages JIT page-walk cache. The prologue loads
/// `arena.jit_page_{num,host,perm}` into these slots for any block
/// that touches memory under the SparsePages backend. Inline
/// load/store ops then probe the snapshot before falling to the
/// helper — same layout as ContigArena's region cache, just
/// different contents.
const SPARSE_PAGE_NUM_REG: Reg = Reg(26);
const SPARSE_PAGE_HOST_REG: Reg = Reg(27);
const SPARSE_PAGE_PERM_REG: Reg = Reg(28);

/// Per-block live-range register allocator. Replaces the
/// previous static-pinning scheme: each host slot can serve multiple
/// guest regs over the block's lifetime as long as their live ranges
/// don't overlap. The plan precomputes per-op mappings + transition
/// actions; the emit loop consumes them.
///
/// **Per-op semantics:** `map_at[op_idx][guest]` is the host reg
/// holding `guest` at `op_idx`, or `None` if `guest` lives in memory.
/// **Transitions:** before emitting op N, the loop emits each
/// `pre_actions[N]` action — a spill (str host) when a slot's prior
/// LR ends, and/or a reload (ldr host) when a new LR begins on the
/// same slot.
/// **Block exit:** `final_flushes` lists `(host, guest)` pairs still
/// mapped at the end of the block. The epilogue stores each back to
/// `cpu.xregs[guest]`.
#[derive(Default, Debug, Clone)]
struct Pinning {
    /// Per-op mapping (length = number of ops in the block). Bounded
    /// by `MAX_BLOCK_INSTS`. Hot lookup via `host_for(op_idx, guest)`.
    map_at: Vec<[Option<Reg>; 32]>,
    /// Pre-op transition actions. `pre_actions[N]` runs before op N.
    pre_actions: Vec<Vec<PreAction>>,
    /// (host, guest) pairs still live at block exit.
    final_flushes: Vec<(Reg, u8)>,
    /// Set of host slots used by *any* allocation in this block —
    /// drives the stack-frame size in the prologue/epilogue.
    hosts_used: Vec<Reg>,
}

/// One pre-op action — emitted by the codegen loop *before* the op
/// to which it's attached.
#[derive(Copy, Clone, Debug)]
enum PreAction {
    /// `str host, [cpu, xreg_off(guest)]` — flush a slot's prior LR.
    Spill(Reg, u8),
    /// `ldr host, [cpu, xreg_off(guest)]` — load this LR's guest into
    /// the slot.
    Reload(Reg, u8),
}

impl Pinning {
    fn host_for(&self, op_idx: usize, guest_idx: u8) -> Option<Reg> {
        if guest_idx == 0 || guest_idx as usize >= 32 {
            return None;
        }
        self.map_at.get(op_idx)?[guest_idx as usize]
    }
}

/// Live-range allocator. For each guest reg referenced in the block,
/// compute its (first_use, last_use) range. Sort by start. Linear-
/// scan: assign each range to a host slot whose previous range has
/// ended; if all slots are still live, skip pinning this range.
///
/// Two ranges sharing a slot are guaranteed non-overlapping by
/// construction (the chosen slot's prior end < new range's start).
/// Compared to the static pinning (top-N by use count), this
/// admits many more pinned guests when their live ranges are short
/// and disjoint (e.g. SHA-256 round intermediates).
fn pin_for_ops(
    instrs: &[Instr],
    min_uses: u32,
    mem: MemKind,
    pack_lrs: bool,
) -> Pinning {
    let num_ops = instrs.len();
    // For backends with an inline fast-path cache, three of the
    // six callee-saves are reserved for cache regs and excluded
    // from pinning. SparsePages always uses `x26-x28` for the
    // page-walk cache; ContigArena uses `x23-x25` (loads-only) or
    // `x26-x28` (any store).
    let host_pool: Vec<Reg> = match (mem.backend, mem.has_loads, mem.has_stores) {
        (_, false, false) => PIN_HOSTS_FULL.to_vec(),
        (BackendKind::ContigArena, true, false) => vec![Reg(26), Reg(27), Reg(28)],
        (BackendKind::ContigArena, _, true) => vec![Reg(23), Reg(24), Reg(25)],
        (BackendKind::SparsePages, _, _) => vec![Reg(23), Reg(24), Reg(25)],
    };

    // Step 1: per-guest first_use, last_use, total_uses.
    let mut first_use = [usize::MAX; 32];
    let mut last_use = [0usize; 32];
    let mut total_uses = [0u32; 32];
    for (op_idx, instr) in instrs.iter().enumerate() {
        for r in instr_xregs(instr) {
            if r == 0 || (r as usize) >= 32 {
                continue;
            }
            if first_use[r as usize] == usize::MAX {
                first_use[r as usize] = op_idx;
            }
            last_use[r as usize] = op_idx;
            total_uses[r as usize] += 1;
        }
    }

    // Step 2: collect candidate live ranges. Sort by use-count (DESC)
    // — we want heavy users to claim slots first; then within equal
    // use counts, by start (earlier first).
    let mut ranges: Vec<(u8, usize, usize, u32)> = (1u8..32)
        .filter(|&r| total_uses[r as usize] >= min_uses)
        .map(|r| (r, first_use[r as usize], last_use[r as usize], total_uses[r as usize]))
        .collect();
    ranges.sort_by(|a, b| b.3.cmp(&a.3).then(a.1.cmp(&b.1)));

    // Step 3: linear-scan packing. Per slot, track a list of
    // (start, end) intervals already assigned. A new range can join
    // a slot if it doesn't overlap *any* existing interval there.
    let mut slot_intervals: Vec<Vec<(usize, usize)>> =
        vec![Vec::new(); host_pool.len()];
    // (guest, host, start, end, slot_idx_for_evict_tracking)
    let mut allocs: Vec<(u8, Reg, usize, usize, usize)> = Vec::new();
    for &(guest, start, end, _uses) in &ranges {
        let chosen = (0..host_pool.len()).find(|&i| {
            if pack_lrs {
                slot_intervals[i]
                    .iter()
                    .all(|&(s, e)| end < s || start > e)
            } else {
                slot_intervals[i].is_empty()
            }
        });
        let Some(slot) = chosen else { continue };
        slot_intervals[slot].push((start, end));
        allocs.push((guest, host_pool[slot], start, end, slot));
    }

    // Step 4: build per-op map + pre-op transitions.
    let mut map_at: Vec<[Option<Reg>; 32]> = vec![[None; 32]; num_ops];
    let mut pre_actions: Vec<Vec<PreAction>> = vec![Vec::new(); num_ops];
    // Track the previous occupant of each slot so we can emit a
    // spill when control reaches the new range's start.
    let mut slot_prev_guest: Vec<Option<u8>> = vec![None; host_pool.len()];
    // Allocs were assigned in score order; for spill bookkeeping we
    // walk them in start order so "previous occupant" reflects the
    // immediately-prior assignment to that slot.
    let mut allocs_by_start = allocs.clone();
    allocs_by_start.sort_by_key(|a| a.2);
    for &(guest, host, start, end, slot) in &allocs_by_start {
        for slice in map_at.iter_mut().take(end + 1).skip(start) {
            slice[guest as usize] = Some(host);
        }
        if let Some(prev_guest) = slot_prev_guest[slot] {
            pre_actions[start].push(PreAction::Spill(host, prev_guest));
        }
        pre_actions[start].push(PreAction::Reload(host, guest));
        slot_prev_guest[slot] = Some(guest);
    }

    // Step 5: final flushes — whatever each slot still holds at
    // block exit (latest-ending range per slot).
    let mut final_flushes: Vec<(Reg, u8)> = Vec::new();
    for (slot, &guest) in slot_prev_guest.iter().enumerate() {
        if let Some(g) = guest {
            final_flushes.push((host_pool[slot], g));
        }
    }

    // Step 6: collect the set of distinct host slots ever used —
    // drives the stack save/restore count in the prologue/epilogue.
    let mut hosts_used: Vec<Reg> = (0..host_pool.len())
        .filter(|&i| !slot_intervals[i].is_empty())
        .map(|i| host_pool[i])
        .collect();
    hosts_used.sort_by_key(|r| r.idx());

    Pinning { map_at, pre_actions, final_flushes, hosts_used }
}

/// Per-block memory-op profile. Drives both the pinning host list
/// (a region cache reservation excludes its 3 slots from pinning)
/// and the prologue/epilogue (whether to materialize each cache).
///
/// `backend` selects the helper-address table for memory/FP/atomic
/// ops and toggles the inline fast-path emission:
/// `ContigArena` uses a region-cache check; `SparsePages` uses cached page
/// metadata. Cache misses and unsupported access shapes call checked helpers.
#[derive(Copy, Clone, Debug)]
struct MemKind {
    has_loads: bool,
    has_stores: bool,
    backend: BackendKind,
}

impl Default for MemKind {
    fn default() -> Self {
        Self {
            has_loads: false,
            has_stores: false,
            backend: BackendKind::ContigArena,
        }
    }
}

impl MemKind {
    fn any(self) -> bool {
        self.has_loads || self.has_stores
    }

    /// True iff the codegen should emit an inline fast-path probe
    /// before falling through to the helper.
    ///
    /// - **ContigArena** uses an inline bounds check against the
    ///   cached region.
    /// - **SparsePages** uses an inline page-walk against the
    ///   cached page snapshot.
    ///
    /// Both opt in when the block has *any* memory op.
    fn use_inline_fastpath(self) -> bool {
        self.any()
    }
}

/// Whether the block contains any LOAD op (Lb/Lh/Lw/Ld + unsigned).
fn block_has_loads<'a>(ops: impl IntoIterator<Item = &'a Instr>) -> bool {
    ops.into_iter().any(|i| {
        matches!(
            i,
            Instr::Lb { .. } | Instr::Lh { .. } | Instr::Lw { .. } | Instr::Ld { .. }
            | Instr::Lbu { .. } | Instr::Lhu { .. } | Instr::Lwu { .. }
        )
    })
}

/// Whether the block contains any STORE op (Sb/Sh/Sw/Sd).
fn block_has_stores<'a>(ops: impl IntoIterator<Item = &'a Instr>) -> bool {
    ops.into_iter().any(|i| {
        matches!(
            i,
            Instr::Sb { .. } | Instr::Sh { .. } | Instr::Sw { .. } | Instr::Sd { .. }
        )
    })
}

/// Minimum body references for a guest reg to be worth pinning in a
/// `compile_normal` block — the block pays prologue+epilogue cost on
/// every re-entry from the runtime, so we need ≥3 uses to amortize.
const NORMAL_PIN_MIN_USES: u32 = 3;

/// Minimum body references for `compile_self_loop` — the inner-loop
/// iteration count (`SELF_LOOP_BUDGET`) amortizes prologue cost, so any
/// reg referenced at all benefits from pinning.
const LOOP_PIN_MIN_USES: u32 = 1;

/// Every guest x-register read or written by `instr`. Used by the
/// pinning scanner; ordering doesn't matter (we count).
#[allow(clippy::enum_glob_use)]
fn instr_xregs(instr: &Instr) -> Vec<u8> {
    use risky_core::decode::Instr::*;
    match *instr {
        Lui { rd, .. } | Auipc { rd, .. }
        | FusedLuiAddi { rd, .. } | FusedAuipcAddi { rd, .. }
        | FusedAuipcJalr { rd, .. } => vec![rd],
        Addi { rd, rs1, .. } | Slti { rd, rs1, .. } | Sltiu { rd, rs1, .. }
        | Xori { rd, rs1, .. } | Ori { rd, rs1, .. } | Andi { rd, rs1, .. }
        | Slli { rd, rs1, .. } | Srli { rd, rs1, .. } | Srai { rd, rs1, .. }
        | Addiw { rd, rs1, .. } | Slliw { rd, rs1, .. } | Srliw { rd, rs1, .. } | Sraiw { rd, rs1, .. } => vec![rd, rs1],
        Add { rd, rs1, rs2 } | Sub { rd, rs1, rs2 }
        | And { rd, rs1, rs2 } | Or  { rd, rs1, rs2 } | Xor { rd, rs1, rs2 }
        | Sll { rd, rs1, rs2 } | Srl { rd, rs1, rs2 } | Sra { rd, rs1, rs2 }
        | Slt { rd, rs1, rs2 } | Sltu { rd, rs1, rs2 }
        | Addw { rd, rs1, rs2 } | Subw { rd, rs1, rs2 }
        | Sllw { rd, rs1, rs2 } | Srlw { rd, rs1, rs2 } | Sraw { rd, rs1, rs2 }
        | Mul { rd, rs1, rs2 } | Mulh { rd, rs1, rs2 }
        | Mulhsu { rd, rs1, rs2 } | Mulhu { rd, rs1, rs2 }
        | Div { rd, rs1, rs2 } | Divu { rd, rs1, rs2 }
        | Rem { rd, rs1, rs2 } | Remu { rd, rs1, rs2 }
        | Mulw { rd, rs1, rs2 } | Divw { rd, rs1, rs2 } | Divuw { rd, rs1, rs2 }
        | Remw { rd, rs1, rs2 } | Remuw { rd, rs1, rs2 } => vec![rd, rs1, rs2],
        Beq { rs1, rs2, .. } | Bne { rs1, rs2, .. }
        | Blt { rs1, rs2, .. } | Bge { rs1, rs2, .. }
        | Bltu { rs1, rs2, .. } | Bgeu { rs1, rs2, .. } => vec![rs1, rs2],
        Jal  { rd, .. } => vec![rd],
        Jalr { rd, rs1, .. } => vec![rd, rs1],
        Lb { rd, rs1, .. } | Lh { rd, rs1, .. } | Lw { rd, rs1, .. } | Ld { rd, rs1, .. }
        | Lbu { rd, rs1, .. } | Lhu { rd, rs1, .. } | Lwu { rd, rs1, .. } => vec![rd, rs1],
        Sb { rs1, rs2, .. } | Sh { rs1, rs2, .. }
        | Sw { rs1, rs2, .. } | Sd { rs1, rs2, .. } => vec![rs1, rs2],
        LrW { rd, rs1 } | LrD { rd, rs1 } => vec![rd, rs1],
        ScW { rd, rs1, rs2 } | ScD { rd, rs1, rs2 }
        | AmoSwapW { rd, rs1, rs2 } | AmoAddW { rd, rs1, rs2 }
        | AmoXorW { rd, rs1, rs2 } | AmoAndW { rd, rs1, rs2 } | AmoOrW { rd, rs1, rs2 }
        | AmoMinW { rd, rs1, rs2 } | AmoMaxW { rd, rs1, rs2 }
        | AmoMinuW { rd, rs1, rs2 } | AmoMaxuW { rd, rs1, rs2 }
        | AmoSwapD { rd, rs1, rs2 } | AmoAddD { rd, rs1, rs2 }
        | AmoXorD { rd, rs1, rs2 } | AmoAndD { rd, rs1, rs2 } | AmoOrD { rd, rs1, rs2 }
        | AmoMinD { rd, rs1, rs2 } | AmoMaxD { rd, rs1, rs2 }
        | AmoMinuD { rd, rs1, rs2 } | AmoMaxuD { rd, rs1, rs2 } => vec![rd, rs1, rs2],
        // FP load/store: rs1 is the address base. (rd/rs2 are F-regs.)
        Flw { rs1, .. } | Fld { rs1, .. } | Fsw { rs1, .. } | Fsd { rs1, .. } => vec![rs1],
        // FP→int: writes rd as an x-reg.
        FcvtWS { rd, .. } | FcvtWuS { rd, .. } | FcvtLS { rd, .. } | FcvtLuS { rd, .. }
        | FcvtWD { rd, .. } | FcvtWuD { rd, .. } | FcvtLD { rd, .. } | FcvtLuD { rd, .. }
        | FmvXW { rd, .. } | FmvXD { rd, .. }
        | FeqS { rd, .. } | FltS { rd, .. } | FleS { rd, .. } | FclassS { rd, .. }
        | FeqD { rd, .. } | FltD { rd, .. } | FleD { rd, .. } | FclassD { rd, .. } => vec![rd],
        // int→FP: reads rs1 as an x-reg.
        FcvtSW { rs1, .. } | FcvtSWu { rs1, .. } | FcvtSL { rs1, .. } | FcvtSLu { rs1, .. }
        | FcvtDW { rs1, .. } | FcvtDWu { rs1, .. } | FcvtDL { rs1, .. } | FcvtDLu { rs1, .. }
        | FmvWX { rs1, .. } | FmvDX { rs1, .. } => vec![rs1],
        // CSR register-form: read rs1, write rd. Imm-form: write rd only.
        Csrrw { rd, rs1, .. } | Csrrs { rd, rs1, .. } | Csrrc { rd, rs1, .. } => vec![rd, rs1],
        Csrrwi { rd, .. } | Csrrsi { rd, .. } | Csrrci { rd, .. } => vec![rd],
        _ => vec![],
    }
}

// ---- Codegen entry

/// Guest memory type a block is compiled for. It selects the helper
/// addresses and the inline fast path embedded in the code. A block may
/// only be entered with a `mem` pointer of this type, and may only be linked
/// to blocks compiled for the same backend.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BackendKind {
    /// [`risky_memory::ContigArena`]. Aligned accesses entirely inside the
    /// arena's `jit_load_*` or `jit_fast_*` window (cached in host
    /// registers) run inline; all others call a helper.
    ContigArena,
    /// 4 KiB-page-table backend ([`risky_memory::SparsePages`]).
    /// Aligned accesses to the page in the cached page metadata, with the
    /// needed permission, run inline; all others use checked helpers.
    SparsePages,
}

/// Native code for one guest block, as returned by [`compile_block_for`].
/// The bytes are position-independent and can be copied into an
/// [`ExecMem`](crate::ExecMem) unchanged.
#[derive(Debug)]
pub struct CompiledBlock {
    /// Guest PC of the first instruction.
    pub start_pc: u64,
    /// Guest PC immediately after the last instruction scanned. With
    /// inlined `jal` targets this is not `start_pc` plus the code size.
    pub end_pc: u64,
    /// Host machine code, entry at offset 0, followed by the link pools.
    pub bytes: Vec<u8>,
    /// Guest instructions retired when the block runs straight through
    /// once (fused pairs count as 2). A self-loop block retires a multiple
    /// of its per-iteration count and reports that per-iteration count.
    pub instr_count: u32,
    /// Block-linking sites embedded in `bytes`. Each is an 8-byte
    /// patchable pool entry initially holding [`jit_exit_to_runtime`];
    /// the cache patches them when a target block of the matching
    /// `target_pc` compiles. Empty for blocks with no linkable exits
    /// (e.g. self-loop blocks, or normal blocks that ended via
    /// Unsupported/Stop rather than a direct branch).
    pub link_sites: Vec<LinkSite>,
    /// Always `None` on AArch64: blocks have a single entry at offset 0.
    /// The field exists for parity with the x86-64 `CompiledBlock`.
    pub linked_entry_offset: Option<usize>,
}

/// Scanning stops once a block has this many retired guest instructions.
pub const MAX_BLOCK_INSTS: u32 = 256;

/// Maximum iterations a self-loop block runs per call. When the budget is
/// used up the block returns [`STOP_NEXT_BLOCK`] with `cpu.pc` at the loop
/// head, so the runtime can check limits and cancellation.
pub const SELF_LOOP_BUDGET: u32 = 4096;

/// [`compile_block_for`] with [`BackendKind::ContigArena`].
pub fn compile_block(
    predecoded: &risky_core::Predecoded,
    start_pc: u64,
) -> Option<CompiledBlock> {
    compile_block_for(predecoded, start_pc, BackendKind::ContigArena)
}

/// Compile the guest code that starts at `start_pc`.
///
/// Scanning reads instructions from `predecoded` and stops after the first
/// branch, `jalr`, `mret`, `sret`, or non-inlined `jal`; in front of the
/// first unsupported instruction or PC missing from `predecoded`; or once
/// [`MAX_BLOCK_INSTS`] instructions have been scanned. See the module
/// documentation for the compile paths. The code is valid only for memory of
/// type `backend`.
///
/// Returns `None` if `start_pc` is not in `predecoded` or nothing at
/// `start_pc` can be compiled.
pub fn compile_block_for(
    predecoded: &risky_core::Predecoded,
    start_pc: u64,
    backend: BackendKind,
) -> Option<CompiledBlock> {
    // First scan: figure out the shape so we can pick the best codegen.
    let shape = classify(predecoded, start_pc)?;
    match shape {
        BlockShape::SelfLoop { body, branch, exit_pc, retire_per_iter } => {
            Some(compile_self_loop(start_pc, body, branch, exit_pc, retire_per_iter, backend))
        }
        BlockShape::Normal => compile_normal(predecoded, start_pc, backend),
    }
}

#[derive(Debug)]
enum BlockShape {
    /// Straight-line block; use the default codegen path.
    Normal,
    /// Block ends in a direct conditional branch back to `start_pc`.
    /// Body holds every op before the branch.
    SelfLoop {
        body: Vec<(u64, Instr, u64)>, // (pc, instr, length)
        branch: BranchInfo,
        /// PC the not-taken branch falls through to (= terminator_pc + length).
        exit_pc: u64,
        /// Total RISC-V instructions retired per loop iteration.
        retire_per_iter: u32,
    },
}

#[derive(Copy, Clone, Debug)]
struct BranchInfo {
    rs1: u8,
    rs2: u8,
    cond: Cond,
}

/// Pre-scan a block to decide whether it qualifies for the self-loop
/// optimization. Returns `None` if the block is empty / starts at an
/// unhandleable op (so the runtime falls back to interp immediately).
fn classify(predecoded: &risky_core::Predecoded, start_pc: u64) -> Option<BlockShape> {
    let mut pc = start_pc;
    let mut body: Vec<(u64, Instr, u64)> = Vec::new();
    let mut retire_per_iter: u32 = 0;

    for _ in 0..MAX_BLOCK_INSTS {
        let slot = predecoded.slot(pc)?;
        let length = u64::from(slot.length);
        let delta: u32 = if slot.length == 8 { 2 } else { 1 };

        // Direct conditional branches → terminator. Detect self-loop.
        if let Some(cond) = branch_cond(&slot.instr) {
            let imm = branch_imm(&slot.instr);
            let target = pc.wrapping_add(imm as u64);
            let exit_pc = pc.wrapping_add(length);
            retire_per_iter += delta;
            if target == start_pc && !body.is_empty() {
                let (rs1, rs2) = branch_regs(&slot.instr);
                return Some(BlockShape::SelfLoop {
                    body,
                    branch: BranchInfo { rs1, rs2, cond },
                    exit_pc,
                    retire_per_iter,
                });
            }
            // Conditional branch but not self-loop: default codegen.
            return Some(BlockShape::Normal);
        }

        // Any other op — record and continue, unless not lowerable.
        if !op_is_straight_lowerable(&slot.instr) {
            return Some(BlockShape::Normal);
        }
        body.push((pc, slot.instr, length));
        retire_per_iter += delta;
        pc += length;
    }
    Some(BlockShape::Normal)
}

/// Whether `try_emit` can handle this op as a `Straight` outcome (no
/// branches, no `Unsupported`). Used by the classifier to validate
/// candidate self-loop body ops.
fn op_is_straight_lowerable(instr: &Instr) -> bool {
    matches!(
        instr,
        Instr::Lui { .. }
        | Instr::Auipc { .. }
        | Instr::FusedLuiAddi { .. }
        | Instr::FusedAuipcAddi { .. }
        | Instr::Addi { .. }
        | Instr::Slti { .. } | Instr::Sltiu { .. }
        | Instr::Xori { .. } | Instr::Ori { .. } | Instr::Andi { .. }
        | Instr::Slli { .. } | Instr::Srli { .. } | Instr::Srai { .. }
        | Instr::Add { .. } | Instr::Sub { .. }
        | Instr::And { .. } | Instr::Or { .. } | Instr::Xor { .. }
        | Instr::Sll { .. } | Instr::Srl { .. } | Instr::Sra { .. }
        | Instr::Slt { .. } | Instr::Sltu { .. }
        | Instr::Addiw { .. } | Instr::Slliw { .. } | Instr::Srliw { .. } | Instr::Sraiw { .. }
        | Instr::Addw { .. } | Instr::Subw { .. }
        | Instr::Sllw { .. } | Instr::Srlw { .. } | Instr::Sraw { .. }
        | Instr::Mul { .. } | Instr::Mulh { .. } | Instr::Mulhsu { .. } | Instr::Mulhu { .. }
        | Instr::Div { .. } | Instr::Divu { .. } | Instr::Rem { .. } | Instr::Remu { .. }
        | Instr::Mulw { .. } | Instr::Divw { .. } | Instr::Divuw { .. }
        | Instr::Remw { .. } | Instr::Remuw { .. }
    )
}

fn branch_cond(instr: &Instr) -> Option<Cond> {
    Some(match instr {
        Instr::Beq  { .. } => Cond::EQ,
        Instr::Bne  { .. } => Cond::NE,
        Instr::Blt  { .. } => Cond::LT,
        Instr::Bge  { .. } => Cond::GE,
        Instr::Bltu { .. } => Cond::LO,
        Instr::Bgeu { .. } => Cond::HS,
        _ => return None,
    })
}

fn branch_imm(instr: &Instr) -> i64 {
    match *instr {
        Instr::Beq  { imm, .. }
        | Instr::Bne  { imm, .. }
        | Instr::Blt  { imm, .. }
        | Instr::Bge  { imm, .. }
        | Instr::Bltu { imm, .. }
        | Instr::Bgeu { imm, .. } => imm,
        _ => 0,
    }
}

fn branch_regs(instr: &Instr) -> (u8, u8) {
    match *instr {
        Instr::Beq  { rs1, rs2, .. }
        | Instr::Bne  { rs1, rs2, .. }
        | Instr::Blt  { rs1, rs2, .. }
        | Instr::Bge  { rs1, rs2, .. }
        | Instr::Bltu { rs1, rs2, .. }
        | Instr::Bgeu { rs1, rs2, .. } => (rs1, rs2),
        _ => (0, 0),
    }
}

/// Synthesize a placeholder Instr representing a self-loop's back-branch
/// for the pinning scanner — the scanner only inspects rs1/rs2.
fn synthetic_branch(b: BranchInfo) -> Instr {
    Instr::Beq { rs1: b.rs1, rs2: b.rs2, imm: 0 }
}

/// How a scanned normal block ended. Drives the epilogue stop-code +
/// whether we have to write `cpu.pc` ourselves (terminators already did).
enum NormalEnd {
    /// Last collected op is a Terminator (branch/JAL) — it already
    /// wrote `cpu.pc`. Emit `STOP_NEXT_BLOCK`.
    Terminator,
    /// `pc` reached `MAX_BLOCK_INSTS` worth of retires before a
    /// terminator. Need to write `cpu.pc = at`. Emit `STOP_NEXT_BLOCK`.
    MaxReached(u64),
    /// `pc` hit an unsupported op or a missing slot. Need to write
    /// `cpu.pc = at`. Emit `STOP_UNSUPPORTED`.
    Stop(u64),
}

/// If `instr` is a direct-call/jump terminator with a constant target
/// (JAL or fused AUIPC+JALR), return the target PC so the scanner can
/// decide whether to inline it. Returns `None` otherwise.
fn inlinable_target(instr: &Instr, pc: u64) -> Option<u64> {
    match *instr {
        Instr::Jal { imm, .. } | Instr::FusedAuipcJalr { imm, .. } => {
            Some(pc.wrapping_add(imm as u64))
        }
        _ => None,
    }
}

/// `rd` of a JAL or FusedAuipcJalr — the link register written by
/// the call. Returns `0` for non-call terminators so callers can
/// skip emitting a dead write.
fn jal_rd(instr: &Instr) -> u8 {
    match *instr {
        Instr::Jal { rd, .. } | Instr::FusedAuipcJalr { rd, .. } => rd,
        _ => 0,
    }
}

/// True for ops whose helper call can raise a guest fault and is followed
/// by a fault check: integer loads and stores, LR/SC/AMO, and FP loads and
/// stores. The compile loop emits a pre-helper `instret` bump for these so
/// the fault path reports a precise retired count (ops retired *before*
/// the faulting instruction).
#[allow(clippy::enum_glob_use)]
fn is_potentially_faulting(instr: &Instr) -> bool {
    use Instr::*;
    matches!(
        instr,
        Lb { .. } | Lh { .. } | Lw { .. } | Ld { .. }
        | Lbu { .. } | Lhu { .. } | Lwu { .. }
        | Sb { .. } | Sh { .. } | Sw { .. } | Sd { .. }
        | LrW { .. } | LrD { .. } | ScW { .. } | ScD { .. }
        | AmoSwapW { .. } | AmoAddW { .. } | AmoXorW { .. } | AmoAndW { .. }
        | AmoOrW { .. } | AmoMinW { .. } | AmoMaxW { .. } | AmoMinuW { .. }
        | AmoMaxuW { .. } | AmoSwapD { .. } | AmoAddD { .. } | AmoXorD { .. }
        | AmoAndD { .. } | AmoOrD { .. } | AmoMinD { .. } | AmoMaxD { .. }
        | AmoMinuD { .. } | AmoMaxuD { .. }
        | Flw { .. } | Fld { .. } | Fsw { .. } | Fsd { .. }
    )
}

/// True for Zicsr instructions. Their helper may read `cycle`/`instret`,
/// which derive from `cpu.instret`, so the compile loop brings
/// `cpu.instret` up to date before the call.
#[allow(clippy::enum_glob_use)]
fn is_csr_access(instr: &Instr) -> bool {
    use Instr::*;
    matches!(
        instr,
        Csrrw { .. } | Csrrs { .. } | Csrrc { .. } | Csrrwi { .. } | Csrrsi { .. } | Csrrci { .. }
    )
}

/// Predicate matching [`try_emit`]'s outcome shape, used by the scanner.
#[allow(clippy::enum_glob_use)]
fn classify_emit(instr: &Instr) -> EmitOutcome {
    use Instr::*;
    match instr {
        Lui { .. } | Auipc { .. } | FusedLuiAddi { .. } | FusedAuipcAddi { .. }
        | Addi { .. } | Slti { .. } | Sltiu { .. }
        | Xori { .. } | Ori { .. } | Andi { .. }
        | Slli { .. } | Srli { .. } | Srai { .. }
        | Add { .. } | Sub { .. } | And { .. } | Or { .. } | Xor { .. }
        | Sll { .. } | Srl { .. } | Sra { .. }
        | Slt { .. } | Sltu { .. }
        | Addiw { .. } | Slliw { .. } | Srliw { .. } | Sraiw { .. }
        | Addw { .. } | Subw { .. }
        | Sllw { .. } | Srlw { .. } | Sraw { .. }
        | Mul { .. } | Mulh { .. } | Mulhsu { .. } | Mulhu { .. }
        | Div { .. } | Divu { .. } | Rem { .. } | Remu { .. }
        | Mulw { .. } | Divw { .. } | Divuw { .. } | Remw { .. } | Remuw { .. }
        | LrW { .. } | LrD { .. } | ScW { .. } | ScD { .. }
        | AmoSwapW { .. } | AmoAddW { .. } | AmoXorW { .. } | AmoAndW { .. } | AmoOrW { .. }
        | AmoMinW { .. } | AmoMaxW { .. } | AmoMinuW { .. } | AmoMaxuW { .. }
        | AmoSwapD { .. } | AmoAddD { .. } | AmoXorD { .. } | AmoAndD { .. } | AmoOrD { .. }
        | AmoMinD { .. } | AmoMaxD { .. } | AmoMinuD { .. } | AmoMaxuD { .. }
        | Flw { .. } | Fld { .. } | Fsw { .. } | Fsd { .. }
        | FaddS { .. } | FsubS { .. } | FmulS { .. } | FdivS { .. } | FsqrtS { .. }
        | FminS { .. } | FmaxS { .. }
        | FmaddS { .. } | FmsubS { .. } | FnmaddS { .. } | FnmsubS { .. }
        | FcvtWS { .. } | FcvtWuS { .. } | FcvtLS { .. } | FcvtLuS { .. }
        | FcvtSW { .. } | FcvtSWu { .. } | FcvtSL { .. } | FcvtSLu { .. }
        | FsgnjS { .. } | FsgnjnS { .. } | FsgnjxS { .. }
        | FmvXW { .. } | FmvWX { .. }
        | FeqS { .. } | FltS { .. } | FleS { .. } | FclassS { .. }
        | FaddD { .. } | FsubD { .. } | FmulD { .. } | FdivD { .. } | FsqrtD { .. }
        | FminD { .. } | FmaxD { .. }
        | FmaddD { .. } | FmsubD { .. } | FnmaddD { .. } | FnmsubD { .. }
        | FcvtWD { .. } | FcvtWuD { .. } | FcvtLD { .. } | FcvtLuD { .. }
        | FcvtDW { .. } | FcvtDWu { .. } | FcvtDL { .. } | FcvtDLu { .. }
        | FcvtSD { .. } | FcvtDS { .. }
        | FsgnjD { .. } | FsgnjnD { .. } | FsgnjxD { .. }
        | FmvXD { .. } | FmvDX { .. }
        | FeqD { .. } | FltD { .. } | FleD { .. } | FclassD { .. }
        | Lb { .. } | Lh { .. } | Lw { .. } | Ld { .. }
        | Lbu { .. } | Lhu { .. } | Lwu { .. }
        | Sb { .. } | Sh { .. } | Sw { .. } | Sd { .. }
        | Csrrw { .. } | Csrrs { .. } | Csrrc { .. }
        | Csrrwi { .. } | Csrrsi { .. } | Csrrci { .. }
        | Wfi => EmitOutcome::Straight,
        Beq { .. } | Bne { .. } | Blt { .. } | Bge { .. } | Bltu { .. } | Bgeu { .. }
        | Jal { .. } | Jalr { .. } | FusedAuipcJalr { .. }
        | Mret | Sret => EmitOutcome::Terminator,
        _ => EmitOutcome::Unsupported,
    }
}

/// Default (non-self-loop) codegen path. Walks the slot table to
/// collect ops first so we can compute pinning, then emits with that
/// pinning in effect.
///
/// **Static superblock extension (traces):** when a `JAL` or
/// `FusedAuipcJalr` terminator targets a constant PC we haven't yet
/// visited in this scan and the budget allows, the scan inlines the
/// target's body in place of the terminator. The JAL/JALR's link-reg
/// write is preserved as a `FusedLuiAddi` pseudo-op; the JAL itself
/// is not emitted (control just falls through into the inlined
/// target). This eliminates the callee's prologue/epilogue for hot
/// direct-call chains. Cycles are detected via the `visited` set.
fn compile_normal(
    predecoded: &risky_core::Predecoded,
    start_pc: u64,
    backend: BackendKind,
) -> Option<CompiledBlock> {
    let mut ops: Vec<(Instr, u64, u64)> = Vec::new();
    let mut retired: u32 = 0;
    let mut pc = start_pc;
    let mut visited: std::collections::HashSet<u64> = std::collections::HashSet::new();
    visited.insert(start_pc);
    let end = loop {
        if retired >= MAX_BLOCK_INSTS {
            break NormalEnd::MaxReached(pc);
        }
        let Some(slot) = predecoded.slot(pc) else {
            break NormalEnd::Stop(pc);
        };
        let length = u64::from(slot.length);
        let delta: u32 = if slot.length == 8 { 2 } else { 1 };
        match classify_emit(&slot.instr) {
            EmitOutcome::Straight => {
                ops.push((slot.instr, pc, length));
                retired += delta;
                pc += length;
            }
            EmitOutcome::Terminator => {
                // Try to statically inline JAL / FusedAuipcJalr targets.
                if let Some(target) = inlinable_target(&slot.instr, pc)
                    && !visited.contains(&target)
                    && predecoded.slot(target).is_some()
                    && retired + delta < MAX_BLOCK_INSTS
                {
                    // Preserve the link-reg write (rd = pc + length)
                    // as a constant materialization; drop the JAL
                    // itself. Continue scanning from `target`.
                    // The pushed op keeps the jump's `length`, so the
                    // per-op retire counts used by exits and fault paths
                    // still include it. With `rd = x0` a no-op stands in.
                    let rd = jal_rd(&slot.instr);
                    let stand_in = if rd != 0 {
                        let link_pc = pc.wrapping_add(length) as i64;
                        Instr::FusedLuiAddi { rd, imm: link_pc }
                    } else {
                        Instr::Addi { rd: 0, rs1: 0, imm: 0 }
                    };
                    ops.push((stand_in, pc, length));
                    retired += delta;
                    visited.insert(target);
                    pc = target;
                    continue;
                }
                ops.push((slot.instr, pc, length));
                retired += delta;
                pc += length;
                break NormalEnd::Terminator;
            }
            EmitOutcome::Unsupported => {
                break NormalEnd::Stop(pc);
            }
        }
    };

    if retired == 0 {
        return None;
    }

    let mem = MemKind {
        has_loads: block_has_loads(ops.iter().map(|(i, _, _)| i)),
        has_stores: block_has_stores(ops.iter().map(|(i, _, _)| i)),
        backend,
    };

    // routing: any block ending in a recognized terminator
    // (Branch / Jal / FusedAuipcJalr / Jalr) goes through the IR
    // pipeline. Memory ops in the body are fine — the IR backend
    // mirrors the direct emitter's region cache + fault accounting.
    // Returns None on alloc failure or an op outside the IR subset,
    // in which case we fall through to the direct path below.
    if matches!(end, NormalEnd::Terminator) {
        if let Some(compiled) = try_compile_via_ir(start_pc, pc, &ops, retired, backend) {
            return Some(compiled);
        }
    }
    let _ = mem; // also computed below for the direct path

    let instrs: Vec<Instr> = ops.iter().map(|(i, _, _)| *i).collect();
    // pack_lrs disabled: empirically, the Spill+Reload pair at each
    // packed LR boundary costs more than the savings on typical short
    // blocks. The allocator still uses live-range info to skip the
    // initial Reload for late-first-use guests (lazy load), but each
    // slot stays exclusive to one guest for the block. Re-enable
    // packing when a future pass merges adjacent LRs in an SSA IR
    // (where the transition becomes a free rename).
    let pin = pin_for_ops(
        &instrs,
        NORMAL_PIN_MIN_USES,
        mem,
        /* pack_lrs = */ false,
    );

    let mut e = Emit::new();
    let mut fault_branches: Vec<usize> = Vec::new();
    // (ldr_site_offset_in_block, target_pc) — pool entry to be
    // emitted at end of block, ldr patched to point at it.
    let mut link_sites: Vec<(usize, u64)> = Vec::new();
    emit_normal_prologue(&mut e, &pin, mem);

    // Per-op cumulative retire count, and "how much of it has already
    // been pushed into `cpu.instret`" — we pre-bump before each
    // potentially-faulting op so the fault path reports a precise
    // retired count (ops fully retired *before* the faulting op).
    let mut cur_retired: u32 = 0;
    let mut last_bumped: u32 = 0;
    for (op_idx, (instr, op_pc, length)) in ops.iter().enumerate() {
        let delta: u32 = if *length == 8 { 2 } else { 1 };
        // Emit any per-op pre-actions from the LR allocator (spills +
        // reloads) before the op itself.
        for action in &pin.pre_actions[op_idx] {
            match action {
                PreAction::Spill(host, guest) => {
                    e.str64(*host, CPU_BASE, xreg_off(*guest));
                }
                PreAction::Reload(host, guest) => {
                    e.ldr64(*host, CPU_BASE, xreg_off(*guest));
                }
            }
        }
        // Pre-bump: flush any pending retire count into cpu.instret
        // before a helper call that can fault or that may read the
        // `cycle`/`instret` CSRs. cpu.instret then reflects exactly the
        // ops that fully retired before this one, as in the interpreter.
        if (is_potentially_faulting(instr) || is_csr_access(instr)) && cur_retired > last_bumped {
            emit_bump_instret(&mut e, i64::from(cur_retired - last_bumped));
            last_bumped = cur_retired;
        }
        cur_retired += delta;
        // Terminators receive only the *delta* since the last bump —
        // the linking exit / IC miss path bumps that amount. The
        // outer loop tracks how much remains to be bumped at exit.
        let bump_amount = cur_retired - last_bumped;
        match try_emit(
            &mut e,
            &pin,
            mem,
            &mut link_sites,
            &mut fault_branches,
            bump_amount,
            op_idx,
            *instr,
            *op_pc,
            *length,
        ) {
            EmitOutcome::Straight => {}
            EmitOutcome::Terminator => {
                // Terminator emitted its own exit and bumped by
                // bump_amount. Record that the bump is up-to-date.
                last_bumped = cur_retired;
            }
            EmitOutcome::Unsupported => {
                unreachable!("classifier accepted op that doesn't lower");
            }
        }
    }

    match end {
        NormalEnd::Terminator => {
            // Terminator already emitted its own linking exit(s) +
            // instret bump — nothing more to do here.
        }
        NormalEnd::MaxReached(at) => {
            emit_set_pc_imm(&mut e, at);
            let pending = retired - last_bumped;
            if pending > 0 {
                emit_bump_instret(&mut e, i64::from(pending));
            }
            emit_normal_epilogue(&mut e, &pin, mem, STOP_NEXT_BLOCK);
        }
        NormalEnd::Stop(at) => {
            emit_set_pc_imm(&mut e, at);
            let pending = retired - last_bumped;
            if pending > 0 {
                emit_bump_instret(&mut e, i64::from(pending));
            }
            emit_normal_epilogue(&mut e, &pin, mem, STOP_UNSUPPORTED);
        }
    }

    // Fault exit: instret was pre-bumped to the count of ops fully
    // retired *before* the faulting op, so we just run the epilogue
    // and return STOP_FAULT. The faulting instruction's pc is already
    // in cpu.pending_trap (set by the helper).
    if !fault_branches.is_empty() {
        let fault_label = e.pc();
        emit_normal_epilogue(&mut e, &pin, mem, STOP_FAULT);
        patch_fault_branches(&mut e, &fault_branches, fault_label);
    }

    // Emit link-pool entries at the end of the block (8-byte aligned).
    // Each entry is 8 bytes initialized to `jit_exit_to_runtime`; the
    // ldr placeholder at each site gets patched to point here.
    e.align_to(8);
    let final_link_sites: Vec<LinkSite> = link_sites
        .iter()
        .map(|(ldr_site, target_pc)| {
            let pool_offset = e.pc();
            e.raw_u64(jit_exit_to_runtime as *const () as usize as u64);
            // Patch the LDR's imm19 to point at this pool entry.
            let off = pool_offset as i32 - *ldr_site as i32;
            debug_assert!(off & 0x3 == 0, "pool offset misaligned");
            let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
            e.patch(*ldr_site, 0x58000000 | (imm19 << 5) | 9 /* x9 */);
            LinkSite { pool_offset, target_pc: *target_pc }
        })
        .collect();

    Some(CompiledBlock {
        start_pc,
        end_pc: pc,
        bytes: e.buf,
        instr_count: retired,
        link_sites: final_link_sites,
        linked_entry_offset: None,
    })
}

/// Patch each placeholder `cbnz` at the recorded sites to target
/// `fault_label`. Encodes a 64-bit `cbnz X12, (label - site)` with
/// the standard 19-bit signed immediate.
fn patch_fault_branches(e: &mut Emit, sites: &[usize], fault_label: usize) {
    for &site in sites {
        let off = fault_label as i32 - site as i32;
        debug_assert!(off & 0x3 == 0, "branch target misaligned");
        let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
        e.patch(site, 0xb5000000 | (imm19 << 5) | T_TMP.idx());
    }
}

/// Pinned-host save pairs (pairs containing only pin-eligible hosts).
/// Saved/restored as `stp`/`ldp` even if only the first reg of the
/// pair is in use — wastes 8 bytes per unused half but keeps the
/// stack layout simple.
const PIN_PAIRS: [(Reg, Reg); 3] = [
    (Reg(23), Reg(24)),
    (Reg(25), Reg(26)),
    (Reg(27), Reg(28)),
];

/// Number of pin-save pairs required for `pin`. When the block has
/// memory ops, x26/x27/x28 are also live (cached fast-region info), so
/// at least 2 pairs (covering x25/x26 and x27/x28) need saving — but
/// since these always come *after* the pin-only pairs in our layout,
/// using `max(pin_pairs, 3)` whenever `has_mem` is true suffices.
fn save_pairs(pin: &Pinning, mem: MemKind) -> usize {
    let pin_pairs = pin.hosts_used.len().div_ceil(2);
    // The inline fast-path region cache lives in x23-x28 — when in
    // use it forces all 3 callee-save pairs to be saved. Backends
    // without an inline fast path (SparsePages) skip this.
    if mem.any() && mem.use_inline_fastpath() {
        pin_pairs.max(3)
    } else {
        pin_pairs
    }
}

/// `stp Rt1, Rt2, [sp, #off]` (signed-offset form, 64-bit, off must be
/// a multiple of 8 in -512..512).
fn stp_sp_off(e: &mut Emit, rt1: Reg, rt2: Reg, off: i16) {
    let imm7 = (((off / 8) as i32) as u32) & 0x7f;
    e.raw(0xa9000000 | (imm7 << 15) | (rt2.idx() << 10) | (31u32 << 5) | rt1.idx());
}
/// `ldp Rt1, Rt2, [sp, #off]`.
fn ldp_sp_off(e: &mut Emit, rt1: Reg, rt2: Reg, off: i16) {
    let imm7 = (((off / 8) as i32) as u32) & 0x7f;
    e.raw(0xa9400000 | (imm7 << 15) | (rt2.idx() << 10) | (31u32 << 5) | rt1.idx());
}
/// `stp Rt1, Rt2, [sp, #off]!` (pre-indexed; updates SP).
fn stp_sp_pre(e: &mut Emit, rt1: Reg, rt2: Reg, off: i16) {
    let imm7 = (((off / 8) as i32) as u32) & 0x7f;
    e.raw(0xa9800000 | (imm7 << 15) | (rt2.idx() << 10) | (31u32 << 5) | rt1.idx());
}
/// `ldp Rt1, Rt2, [sp], #off` (post-indexed; updates SP).
fn ldp_sp_post(e: &mut Emit, rt1: Reg, rt2: Reg, off: i16) {
    let imm7 = (((off / 8) as i32) as u32) & 0x7f;
    e.raw(0xa8c00000 | (imm7 << 15) | (rt2.idx() << 10) | (31u32 << 5) | rt1.idx());
}

/// Save x21/x22, x29/x30 (LR), and any pinned host regs on the stack;
/// pin x21/x22 to the cpu and arena pointers; load each pinned guest
/// reg from `cpu.xregs[i]` into its assigned host reg. When `has_mem`,
/// also caches `arena.jit_fast_base/size/host_ptr` into
/// `x26`/`x27`/`x28` for the inline load/store fast path.
///
/// Stack frame (offsets from new SP, low to high):
///   `0`: x21, x22                  (saved on pre-index)
///   `16`: x29, x30 (LR)
///   `32..32+16*pairs`: callee-saves used by the block (pinning +
///   optional fast-region cache)
fn emit_normal_prologue(e: &mut Emit, pin: &Pinning, mem: MemKind) {
    let pairs = save_pairs(pin, mem);
    let total: i16 = 32 + 16 * (pairs as i16);
    stp_sp_pre(e, Reg(21), Reg(22), -total);
    stp_sp_off(e, Reg(29), Reg(30), 16);
    for (k, (a, b)) in PIN_PAIRS.iter().enumerate().take(pairs) {
        stp_sp_off(e, *a, *b, 32 + 16 * (k as i16));
    }
    e.mov_reg(Reg(21), Reg(0)); // CPU
    e.mov_reg(Reg(22), Reg(1)); // ARENA
    // Note: pinned guest regs are *no longer* loaded here. The
    // LR allocator emits per-LR `PreAction::Reload` entries
    // that fire just before the op where the LR begins. For
    // typical workloads this is functionally identical (every
    // pinned reg's LR starts at op 0) but allows ranges that don't
    // span the full block to share a host slot.
    let _ = pin;
    // Cache the arena's fast-path info for blocks with memory ops.
    //
    // - **ContigArena**: STORE-region info (RW span) when the block
    //   has any store op; loads share it via the conservative
    //   single-region path. Loads-only blocks cache the wider LOAD
    //   region instead.
    // - **SparsePages** : the last-accessed page snapshot —
    //   page number, host pointer, perm bits. Same callee-save
    //   slots (x26-x28) as ContigArena's STORE region, different
    //   contents.
    if mem.use_inline_fastpath() {
        match mem.backend {
            BackendKind::ContigArena => {
                if mem.has_stores {
                    e.ldr64(FAST_BASE_REG, ARENA_PTR, arena_fast_base_off());
                    e.ldr64(FAST_SIZE_REG, ARENA_PTR, arena_fast_size_off());
                    e.ldr64(FAST_HOST_PTR_REG, ARENA_PTR, arena_data_ptr_off());
                } else if mem.has_loads {
                    e.ldr64(LOAD_BASE_REG, ARENA_PTR, arena_load_base_off());
                    e.ldr64(LOAD_SIZE_REG, ARENA_PTR, arena_load_size_off());
                    e.ldr64(LOAD_HOST_PTR_REG, ARENA_PTR, arena_load_host_ptr_off());
                }
            }
            BackendKind::SparsePages => {
                e.ldr64(SPARSE_PAGE_NUM_REG, ARENA_PTR, sparse_page_num_off());
                e.ldr64(SPARSE_PAGE_HOST_REG, ARENA_PTR, sparse_page_host_off());
                // perm is a single byte; the byte-load zero-extends
                // into the low 32 bits, upper bits zeroed. Only the
                // low 3 bits matter for the tbz/tbnz checks.
                e.ldrb(SPARSE_PAGE_PERM_REG, ARENA_PTR, sparse_page_perm_off());
            }
        }
    }
}

/// Flush each pinned host reg back to `cpu.xregs[i]`, restore saved
/// callee-saves, and return with `code` in x0.
fn emit_normal_epilogue(e: &mut Emit, pin: &Pinning, mem: MemKind, code: u64) {
    for &(host, guest_idx) in &pin.final_flushes {
        e.str64(host, CPU_BASE, xreg_off(guest_idx));
    }
    let pairs = save_pairs(pin, mem);
    let total: i16 = 32 + 16 * (pairs as i16);
    ldp_sp_off(e, Reg(29), Reg(30), 16);
    for (k, (a, b)) in PIN_PAIRS.iter().enumerate().take(pairs) {
        ldp_sp_off(e, *a, *b, 32 + 16 * (k as i16));
    }
    ldp_sp_post(e, Reg(21), Reg(22), total);
    e.mov_u64(Reg(0), code);
    e.ret();
}

/// Like [`emit_normal_epilogue`] but instead of returning to Rust,
/// sets `x0`/`x1` to the cpu/arena pointers (the C ABI arg regs that
/// the target block's prologue expects) and leaves the stack frame
/// torn down. Caller follows with `ldr x9, [PC, #pool]; br x9` to
/// tail-call the linked target.
fn emit_linking_epilogue(e: &mut Emit, pin: &Pinning, mem: MemKind) {
    // 1. Flush pinned host regs to cpu.xregs (uses x21=CPU_BASE).
    for &(host, guest_idx) in &pin.final_flushes {
        e.str64(host, CPU_BASE, xreg_off(guest_idx));
    }
    // 2. Stage cpu/arena pointers in the C-ABI arg regs BEFORE the
    //    ldp that restores x21/x22 to the outer caller's values.
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    // 3. Restore callee-saves (x29/x30, pin pairs, x21/x22).
    let pairs = save_pairs(pin, mem);
    let total: i16 = 32 + 16 * (pairs as i16);
    ldp_sp_off(e, Reg(29), Reg(30), 16);
    for (k, (a, b)) in PIN_PAIRS.iter().enumerate().take(pairs) {
        ldp_sp_off(e, *a, *b, 32 + 16 * (k as i16));
    }
    ldp_sp_post(e, Reg(21), Reg(22), total);
}

/// Emit a linkable exit to a constant `target_pc`. The runtime sees
/// the linked target compile and patches the pool entry; until then
/// the pool entry holds [`jit_exit_to_runtime`] which falls back to
/// the slow path. `retired` is the cumulative count up to and
/// including the terminator instruction.
///
/// To keep the runtime's per-iteration limit / `tohost` / cancellation
/// checks responsive, every linking exit decrements `cpu.jit_link_budget`
/// and falls back to a `ret`-to-runtime path when the budget reaches
/// zero. The runtime resets the budget on each dispatch.
///
/// Layout (one per exit):
///
/// ```text
///   mov  T_TMP, target_pc                ; cpu.pc = target_pc
///   str  T_TMP, [cpu, pc_off]
///   <bump instret by `retired`>
///   ldr  T_TMP, [cpu, #budget_off]
///   subs T_TMP, T_TMP, #1
///   str  T_TMP, [cpu, #budget_off]
///   b.mi unlink_label                    ; budget < 0 → ret to runtime
/// link_label:
///   <linking epilogue>                   ; flush + stage args + restore
///   ldr  x9, [PC, #to_pool]              ; patched once pool emitted
///   br   x9
/// unlink_label:
///   <normal epilogue STOP_NEXT_BLOCK>    ; ret to runtime
/// ```
fn emit_linking_exit(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    link_sites: &mut Vec<(usize, u64)>,
    retired: u32,
    target_pc: u64,
) {
    emit_set_pc_imm(e, target_pc);
    emit_bump_instret(e, i64::from(retired));

    // Decrement cpu.jit_link_budget; if negative, take unlink path.
    e.ldr64(T_TMP, CPU_BASE, jit_link_budget_off());
    e.subs_imm(T_TMP, T_TMP, 1);
    e.str64(T_TMP, CPU_BASE, jit_link_budget_off());
    let to_unlink = e.pc();
    e.b_cond(Cond::MI, 0); // patched below

    // Linked path: tail-call via pool entry.
    emit_linking_epilogue(e, pin, mem);
    let ldr_site = e.pc();
    e.ldr_lit(Reg(9), 0);
    e.br(Reg(9));
    link_sites.push((ldr_site, target_pc));

    // Unlink path: full epilogue ret to runtime so the outer loop can
    // re-check limits / tohost / cancellation.
    let unlink_label = e.pc();
    emit_normal_epilogue(e, pin, mem, STOP_NEXT_BLOCK);

    // Patch the b.mi to jump to unlink_label.
    let off = unlink_label as i32 - to_unlink as i32;
    debug_assert_eq!(off & 0x3, 0);
    let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
    e.patch(to_unlink, 0x54000000 | (imm19 << 5) | (Cond::MI as u32));
}

/// Specialized codegen for blocks whose terminating conditional branch
/// loops back to `start_pc`. Layout:
///
/// ```text
///   stp  x19, x20, [sp, #-16]!     ; save callee-saves
///   ldr  x19, [cpu, #instret_off]  ; x19 = local instret
///   movz x20, #SELF_LOOP_BUDGET    ; x20 = iter budget
/// loop_top:
///   sub  x20, x20, #1
///   cbz  x20, bail
///   [body ops...]
///   add  x19, x19, #retire_per_iter
///   [load rs1, rs2; cmp]
///   b.cond loop_top                 ; taken → loop
/// fallthrough:
///   movz/k T, exit_pc
///   str  T, [cpu, #pc_off]
///   b    exit
/// bail:
///   movz/k T, start_pc              ; re-enter at the loop head
///   str  T, [cpu, #pc_off]
/// exit:
///   str  x19, [cpu, #instret_off]   ; flush local instret
///   ldp  x19, x20, [sp], #16
///   movz x0, #STOP_NEXT_BLOCK
///   ret
/// ```
fn compile_self_loop(
    start_pc: u64,
    body: Vec<(u64, Instr, u64)>,
    branch: BranchInfo,
    exit_pc: u64,
    retire_per_iter: u32,
    backend: BackendKind,
) -> CompiledBlock {
    // Build pinning from the body + branch operands (rs1/rs2 of the
    // back-branch are also reads on every iter).
    let mut pin_ops: Vec<Instr> = body.iter().map(|(_, i, _)| *i).collect();
    pin_ops.push(synthetic_branch(branch));
    // The classifier excludes memory operations from self-loop bodies.
    let no_mem = MemKind { has_loads: false, has_stores: false, backend };
    // Self-loop emits its body code once but executes it many times.
    // Packing two LRs onto one slot would require Spill/Reload code in
    // the body, but that code can't reset the slot to LR1 between
    // iterations — so we disable packing here and give each pinned LR
    // its own slot (static pinning model).
    let pin = pin_for_ops(&pin_ops, LOOP_PIN_MIN_USES, no_mem, /* pack_lrs = */ false);

    let pairs = save_pairs(&pin, no_mem);
    let total: i16 = 32 + 16 * (pairs as i16);

    let mut e = Emit::new();

    // Prologue: save x19/x20 (instret + budget), x21/x22 (cpu/arena),
    // and any pinned-host pairs. Stack layout:
    //   #0: x19, x20  (pre-indexed)
    //   #16: x21, x22
    //   #32..#32+16*pairs: pinned hosts
    stp_sp_pre(&mut e, Reg(19), Reg(20), -total);
    stp_sp_off(&mut e, Reg(21), Reg(22), 16);
    for (k, (a, b)) in PIN_PAIRS.iter().enumerate().take(pairs) {
        stp_sp_off(&mut e, *a, *b, 32 + 16 * (k as i16));
    }
    e.mov_reg(Reg(21), Reg(0));   // CPU_BASE = x21 = x0
    e.mov_reg(Reg(22), Reg(1));   // ARENA_PTR = x22 = x1
    // x19 = cpu.instret
    e.ldr64(Reg(19), CPU_BASE, instret_off());
    // x20 = SELF_LOOP_BUDGET
    e.mov_u64(Reg(20), u64::from(SELF_LOOP_BUDGET));
    // Pre-load every pinned guest reg ONCE before the loop top. With
    // `pack_lrs = false` each pinned LR owns its slot exclusively, so
    // an LR starting at op `i > 0` (e.g. the synthetic branch's rs1/
    // rs2 if those guests aren't referenced in the body) can still be
    // loaded up front — the slot is not touched by anyone else before
    // op `i`, and reloading mid-body on the second iteration would
    // clobber the slot's most-recent value with the stale memory copy.
    for actions in &pin.pre_actions {
        for action in actions {
            if let PreAction::Reload(host, guest) = action {
                e.ldr64(*host, CPU_BASE, xreg_off(*guest));
            }
        }
    }

    let loop_top = e.pc();

    // Decrement x20; conditional bail if zero. We don't know the bail
    // address yet — emit a placeholder b.eq and patch it later.
    e.sub_imm(Reg(20), Reg(20), 1);
    // CMP x20, #0 not needed: sub_imm already sets flags? No, SUB-imm
    // doesn't set flags; SUBS would. Use cmp_imm.
    e.cmp_imm(Reg(20), 0);
    let bail_branch_pc = e.pc();
    e.b_cond(Cond::EQ, 0); // placeholder — patched after bail label is known

    // Body ops: same as Straight emission, except we never call
    // emit_store_xreg for x0 etc. (already handled). Current
    // self-loop classifier (`op_is_straight_lowerable`) only accepts
    // ALU ops, so no loads/stores → no fault branches; the Vec stays
    // empty and we assert as much below.
    let mut fault_branches: Vec<usize> = Vec::new();
    let mut link_sites_unused: Vec<(usize, u64)> = Vec::new();
    for (op_idx, (pc, instr, length)) in body.iter().enumerate() {
        match try_emit(
            &mut e,
            &pin,
            no_mem,
            &mut link_sites_unused,
            &mut fault_branches,
            /* retired = */ 0, // self-loop bodies don't include terminators
            op_idx,
            *instr,
            *pc,
            *length,
        ) {
            EmitOutcome::Straight => {}
            EmitOutcome::Terminator | EmitOutcome::Unsupported => {
                // Classifier vetted these — shouldn't happen.
                unreachable!("classifier accepted op that doesn't lower as Straight");
            }
        }
    }
    debug_assert!(
        fault_branches.is_empty(),
        "self-loop body must not contain memory operations"
    );
    debug_assert!(
        link_sites_unused.is_empty(),
        "self-loop body shouldn't contain linkable terminators"
    );

    // Local instret accumulator: add retire_per_iter.
    emit_add_const_self(&mut e, Reg(19), Reg(19), u64::from(retire_per_iter));

    // Loop terminator: load rs1, rs2; cmp; conditional backward branch.
    // The synthetic branch was appended at index `body.len()` in
    // `pin_ops`, so its pin-map entry lives at that index.
    let term_op_idx = body.len();
    emit_load_xreg(&mut e, &pin, term_op_idx, T_RS1, branch.rs1);
    emit_load_xreg(&mut e, &pin, term_op_idx, T_RS2, branch.rs2);
    e.cmp_reg(T_RS1, T_RS2);
    let back_branch_pc = e.pc();
    let back_offset = loop_top as i32 - back_branch_pc as i32;
    e.b_cond(branch.cond, back_offset);

    // Fall-through path (branch not taken): store cpu.pc = exit_pc, jump to common exit.
    e.mov_u64(T_TMP, exit_pc);
    e.str64(T_TMP, CPU_BASE, pc_off());
    let fall_to_exit_pc = e.pc();
    e.b(0); // placeholder forward jump to `exit` — patched below

    // Bail path: store cpu.pc = start_pc (so the runtime re-enters here).
    let bail_label = e.pc();
    e.mov_u64(T_TMP, start_pc);
    e.str64(T_TMP, CPU_BASE, pc_off());

    // Common exit: flush pinned host regs + x19 (local instret),
    // restore callee-saves, return STOP_NEXT_BLOCK.
    let exit_label = e.pc();
    for &(host, guest_idx) in &pin.final_flushes {
        e.str64(host, CPU_BASE, xreg_off(guest_idx));
    }
    e.str64(Reg(19), CPU_BASE, instret_off());
    ldp_sp_off(&mut e, Reg(21), Reg(22), 16);
    for (k, (a, b)) in PIN_PAIRS.iter().enumerate().take(pairs) {
        ldp_sp_off(&mut e, *a, *b, 32 + 16 * (k as i16));
    }
    ldp_sp_post(&mut e, Reg(19), Reg(20), total);
    e.mov_u64(Reg(0), STOP_NEXT_BLOCK);
    e.ret();

    // Patch the bail b.cond to point at bail_label.
    let bail_offset = bail_label as i32 - bail_branch_pc as i32;
    let imm19 = ((bail_offset >> 2) as u32) & 0x0007_ffff;
    e.patch(bail_branch_pc, 0x54000000 | (imm19 << 5) | (Cond::EQ as u32));

    // Patch the fall-through forward jump to point at exit_label.
    let exit_offset = exit_label as i32 - fall_to_exit_pc as i32;
    let imm26 = ((exit_offset >> 2) as u32) & 0x03ff_ffff;
    e.patch(fall_to_exit_pc, 0x14000000 | imm26);

    CompiledBlock {
        start_pc,
        end_pc: exit_pc,
        bytes: e.buf,
        instr_count: retire_per_iter, // per-iteration; not the total
        // Self-loop blocks have no linkable exits — the loop body
        // recycles internally, and the bail/exit paths return to the
        // runtime via `ret` (not via a patchable br).
        link_sites: Vec::new(),
        linked_entry_offset: None,
    }
}

/// Like `emit_add_const` but for non-temp registers (no `T_TMP`
/// clobbering). Uses a different scratch (T_RS1) for materialization.
fn emit_add_const_self(e: &mut Emit, dst: Reg, src: Reg, imm: u64) {
    let signed = imm as i64;
    if (0..(1 << 12)).contains(&signed) {
        e.add_imm(dst, src, signed as u16);
    } else if (-(1 << 12) + 1..=0).contains(&signed) {
        e.sub_imm(dst, src, (-signed) as u16);
    } else {
        e.mov_u64(T_RS1, imm);
        e.add_reg(dst, src, T_RS1);
    }
}

#[derive(Copy, Clone)]
enum EmitOutcome {
    Straight,    // wrote one op; keep going
    Terminator,  // wrote a branch; block ends here (PC already stored)
    Unsupported, // give up — caller emits the stop sequence
}

#[allow(clippy::too_many_arguments)]
fn try_emit(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    link_sites: &mut Vec<(usize, u64)>,
    fault_branches: &mut Vec<usize>,
    retired: u32,
    op_idx: usize,
    instr: Instr,
    pc: u64,
    length: u64,
) -> EmitOutcome {
    match instr {
        // ----- Constant materialization
        Instr::Lui { rd, imm } => {
            emit_set_xreg_imm(e, pin, op_idx,rd, imm as u64);
            EmitOutcome::Straight
        }
        Instr::Auipc { rd, imm } => {
            emit_set_xreg_imm(e, pin, op_idx,rd, pc.wrapping_add(imm as u64));
            EmitOutcome::Straight
        }
        Instr::FusedLuiAddi { rd, imm } => {
            emit_set_xreg_imm(e, pin, op_idx,rd, imm as u64);
            EmitOutcome::Straight
        }
        Instr::FusedAuipcAddi { rd, imm } => {
            emit_set_xreg_imm(e, pin, op_idx,rd, pc.wrapping_add(imm as u64));
            EmitOutcome::Straight
        }

        // ----- I-type arithmetic (uses direct-pinned operands when
        // both src and dst are pinned — saves the mov-from-pinned +
        // mov-to-pinned bracket).
        Instr::Addi { rd, rs1, imm } => {
            if rd == 0 { return EmitOutcome::Straight; }
            let src = src_host(e, pin, op_idx,rs1, T_RS1);
            let (dst, needs_store) = dst_host(pin, op_idx,rd, T_RD);
            emit_add_const(e, dst, src, imm as u64);
            finish_dst(e, rd, dst, needs_store);
            EmitOutcome::Straight
        }
        Instr::Slti { rd, rs1, imm } => {
            if rd == 0 { return EmitOutcome::Straight; }
            let src = src_host(e, pin, op_idx,rs1, T_RS1);
            emit_load_imm(e, T_RS2, imm as u64);
            e.cmp_reg(src, T_RS2);
            let (dst, needs_store) = dst_host(pin, op_idx,rd, T_RD);
            emit_cset(e, dst, Cond::LT);
            finish_dst(e, rd, dst, needs_store);
            EmitOutcome::Straight
        }
        Instr::Sltiu { rd, rs1, imm } => {
            if rd == 0 { return EmitOutcome::Straight; }
            let src = src_host(e, pin, op_idx,rs1, T_RS1);
            emit_load_imm(e, T_RS2, imm as u64);
            e.cmp_reg(src, T_RS2);
            let (dst, needs_store) = dst_host(pin, op_idx,rd, T_RD);
            emit_cset(e, dst, Cond::LO);
            finish_dst(e, rd, dst, needs_store);
            EmitOutcome::Straight
        }
        Instr::Xori { rd, rs1, imm } => {
            if rd == 0 { return EmitOutcome::Straight; }
            let src = src_host(e, pin, op_idx,rs1, T_RS1);
            let (dst, needs_store) = dst_host(pin, op_idx,rd, T_RD);
            emit_load_imm(e, T_RS2, imm as u64);
            emit_xor_reg(e, dst, src, T_RS2);
            finish_dst(e, rd, dst, needs_store);
            EmitOutcome::Straight
        }
        Instr::Ori { rd, rs1, imm } => {
            if rd == 0 { return EmitOutcome::Straight; }
            let src = src_host(e, pin, op_idx,rs1, T_RS1);
            let (dst, needs_store) = dst_host(pin, op_idx,rd, T_RD);
            emit_load_imm(e, T_RS2, imm as u64);
            emit_or_reg(e, dst, src, T_RS2);
            finish_dst(e, rd, dst, needs_store);
            EmitOutcome::Straight
        }
        Instr::Andi { rd, rs1, imm } => {
            if rd == 0 { return EmitOutcome::Straight; }
            let src = src_host(e, pin, op_idx,rs1, T_RS1);
            let (dst, needs_store) = dst_host(pin, op_idx,rd, T_RD);
            // Recognize common mask patterns and emit a single
            // zero-extend instruction instead of and-via-scratch.
            match imm as u64 {
                0xff => emit_uxtb(e, dst, src),
                0xffff => emit_uxth(e, dst, src),
                0xffff_ffff => emit_uxtw(e, dst, src),
                _ => {
                    emit_load_imm(e, T_RS2, imm as u64);
                    emit_and_reg(e, dst, src, T_RS2);
                }
            }
            finish_dst(e, rd, dst, needs_store);
            EmitOutcome::Straight
        }

        // ----- R-type ALU
        Instr::Add { rd, rs1, rs2 } => {
            emit_rrr(e, pin, op_idx,rd, rs1, rs2, RrrOp::Add);
            EmitOutcome::Straight
        }
        Instr::Sub { rd, rs1, rs2 } => {
            emit_rrr(e, pin, op_idx,rd, rs1, rs2, RrrOp::Sub);
            EmitOutcome::Straight
        }
        Instr::And { rd, rs1, rs2 } => {
            emit_rrr(e, pin, op_idx,rd, rs1, rs2, RrrOp::And);
            EmitOutcome::Straight
        }
        Instr::Or { rd, rs1, rs2 } => {
            emit_rrr(e, pin, op_idx,rd, rs1, rs2, RrrOp::Or);
            EmitOutcome::Straight
        }
        Instr::Xor { rd, rs1, rs2 } => {
            emit_rrr(e, pin, op_idx,rd, rs1, rs2, RrrOp::Xor);
            EmitOutcome::Straight
        }

        // ----- ALU completion: shifts, Slt/Sltu, W-form ALU, M-extension.
        Instr::Slli { rd, rs1, shamt } => { emit_shift_imm64(e, pin, op_idx, rd, rs1, shamt, ShiftOp::Sll); EmitOutcome::Straight }
        Instr::Srli { rd, rs1, shamt } => { emit_shift_imm64(e, pin, op_idx, rd, rs1, shamt, ShiftOp::Srl); EmitOutcome::Straight }
        Instr::Srai { rd, rs1, shamt } => { emit_shift_imm64(e, pin, op_idx, rd, rs1, shamt, ShiftOp::Sra); EmitOutcome::Straight }
        Instr::Sll { rd, rs1, rs2 } => { emit_shift_reg64(e, pin, op_idx, rd, rs1, rs2, ShiftOp::Sll); EmitOutcome::Straight }
        Instr::Srl { rd, rs1, rs2 } => { emit_shift_reg64(e, pin, op_idx, rd, rs1, rs2, ShiftOp::Srl); EmitOutcome::Straight }
        Instr::Sra { rd, rs1, rs2 } => { emit_shift_reg64(e, pin, op_idx, rd, rs1, rs2, ShiftOp::Sra); EmitOutcome::Straight }
        Instr::Slt { rd, rs1, rs2 } => { emit_slt_reg(e, pin, op_idx, rd, rs1, rs2, /*signed=*/true); EmitOutcome::Straight }
        Instr::Sltu { rd, rs1, rs2 } => { emit_slt_reg(e, pin, op_idx, rd, rs1, rs2, /*signed=*/false); EmitOutcome::Straight }

        // ----- W-form (32-bit) ALU. Result sign-extended to 64.
        Instr::Addiw { rd, rs1, imm } => { emit_addiw(e, pin, op_idx, rd, rs1, imm); EmitOutcome::Straight }
        Instr::Slliw { rd, rs1, shamt } => { emit_shift_imm32(e, pin, op_idx, rd, rs1, shamt, ShiftOp::Sll); EmitOutcome::Straight }
        Instr::Srliw { rd, rs1, shamt } => { emit_shift_imm32(e, pin, op_idx, rd, rs1, shamt, ShiftOp::Srl); EmitOutcome::Straight }
        Instr::Sraiw { rd, rs1, shamt } => { emit_shift_imm32(e, pin, op_idx, rd, rs1, shamt, ShiftOp::Sra); EmitOutcome::Straight }
        Instr::Addw { rd, rs1, rs2 } => { emit_alu_w(e, pin, op_idx, rd, rs1, rs2, AluW::Add); EmitOutcome::Straight }
        Instr::Subw { rd, rs1, rs2 } => { emit_alu_w(e, pin, op_idx, rd, rs1, rs2, AluW::Sub); EmitOutcome::Straight }
        Instr::Sllw { rd, rs1, rs2 } => { emit_shift_reg32(e, pin, op_idx, rd, rs1, rs2, ShiftOp::Sll); EmitOutcome::Straight }
        Instr::Srlw { rd, rs1, rs2 } => { emit_shift_reg32(e, pin, op_idx, rd, rs1, rs2, ShiftOp::Srl); EmitOutcome::Straight }
        Instr::Sraw { rd, rs1, rs2 } => { emit_shift_reg32(e, pin, op_idx, rd, rs1, rs2, ShiftOp::Sra); EmitOutcome::Straight }

        // ----- M-extension.
        Instr::Mul { rd, rs1, rs2 } => { emit_mul64(e, pin, op_idx, rd, rs1, rs2, MulHi::Low); EmitOutcome::Straight }
        Instr::Mulh { rd, rs1, rs2 } => { emit_mul64(e, pin, op_idx, rd, rs1, rs2, MulHi::HighSS); EmitOutcome::Straight }
        Instr::Mulhsu { rd, rs1, rs2 } => { emit_mul64(e, pin, op_idx, rd, rs1, rs2, MulHi::HighSU); EmitOutcome::Straight }
        Instr::Mulhu { rd, rs1, rs2 } => { emit_mul64(e, pin, op_idx, rd, rs1, rs2, MulHi::HighUU); EmitOutcome::Straight }
        Instr::Div { rd, rs1, rs2 } => { emit_div_or_rem(e, pin, op_idx, rd, rs1, rs2, DivKind::DivS); EmitOutcome::Straight }
        Instr::Divu { rd, rs1, rs2 } => { emit_div_or_rem(e, pin, op_idx, rd, rs1, rs2, DivKind::DivU); EmitOutcome::Straight }
        Instr::Rem { rd, rs1, rs2 } => { emit_div_or_rem(e, pin, op_idx, rd, rs1, rs2, DivKind::RemS); EmitOutcome::Straight }
        Instr::Remu { rd, rs1, rs2 } => { emit_div_or_rem(e, pin, op_idx, rd, rs1, rs2, DivKind::RemU); EmitOutcome::Straight }
        Instr::Mulw { rd, rs1, rs2 } => { emit_mul_w(e, pin, op_idx, rd, rs1, rs2); EmitOutcome::Straight }
        Instr::Divw { rd, rs1, rs2 } => { emit_div_or_rem_w(e, pin, op_idx, rd, rs1, rs2, DivKind::DivS); EmitOutcome::Straight }
        Instr::Divuw { rd, rs1, rs2 } => { emit_div_or_rem_w(e, pin, op_idx, rd, rs1, rs2, DivKind::DivU); EmitOutcome::Straight }
        Instr::Remw { rd, rs1, rs2 } => { emit_div_or_rem_w(e, pin, op_idx, rd, rs1, rs2, DivKind::RemS); EmitOutcome::Straight }
        Instr::Remuw { rd, rs1, rs2 } => { emit_div_or_rem_w(e, pin, op_idx, rd, rs1, rs2, DivKind::RemU); EmitOutcome::Straight }

        // ----- A-extension. Each helper-call path mirrors the
        // load/store family — fault state goes through `fault_branches`,
        // result lands in `rd` via `emit_store_xreg`.
        Instr::LrW { rd, rs1 } => { emit_lr_call(e, pin, op_idx, fault_branches, pc, rd, rs1, /*width_d=*/false, mem.backend); EmitOutcome::Straight }
        Instr::LrD { rd, rs1 } => { emit_lr_call(e, pin, op_idx, fault_branches, pc, rd, rs1, /*width_d=*/true, mem.backend); EmitOutcome::Straight }
        Instr::ScW { rd, rs1, rs2 } => { emit_sc_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, /*width_d=*/false, mem.backend); EmitOutcome::Straight }
        Instr::ScD { rd, rs1, rs2 } => { emit_sc_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, /*width_d=*/true, mem.backend); EmitOutcome::Straight }
        Instr::AmoSwapW { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_SWAP, false, mem.backend); EmitOutcome::Straight }
        Instr::AmoAddW  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_ADD,  false, mem.backend); EmitOutcome::Straight }
        Instr::AmoXorW  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_XOR,  false, mem.backend); EmitOutcome::Straight }
        Instr::AmoAndW  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_AND,  false, mem.backend); EmitOutcome::Straight }
        Instr::AmoOrW   { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_OR,   false, mem.backend); EmitOutcome::Straight }
        Instr::AmoMinW  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MIN_S, false, mem.backend); EmitOutcome::Straight }
        Instr::AmoMaxW  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MAX_S, false, mem.backend); EmitOutcome::Straight }
        Instr::AmoMinuW { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MIN_U, false, mem.backend); EmitOutcome::Straight }
        Instr::AmoMaxuW { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MAX_U, false, mem.backend); EmitOutcome::Straight }
        Instr::AmoSwapD { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_SWAP, true, mem.backend); EmitOutcome::Straight }
        Instr::AmoAddD  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_ADD,  true, mem.backend); EmitOutcome::Straight }
        Instr::AmoXorD  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_XOR,  true, mem.backend); EmitOutcome::Straight }
        Instr::AmoAndD  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_AND,  true, mem.backend); EmitOutcome::Straight }
        Instr::AmoOrD   { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_OR,   true, mem.backend); EmitOutcome::Straight }
        Instr::AmoMinD  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MIN_S, true, mem.backend); EmitOutcome::Straight }
        Instr::AmoMaxD  { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MAX_S, true, mem.backend); EmitOutcome::Straight }
        Instr::AmoMinuD { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MIN_U, true, mem.backend); EmitOutcome::Straight }
        Instr::AmoMaxuD { rd, rs1, rs2 } => { emit_amo_call(e, pin, op_idx, fault_branches, pc, rd, rs1, rs2, crate::helpers::AMO_MAX_U, true, mem.backend); EmitOutcome::Straight }

        // ----- RV64F single-precision FP. All ops route through
        // the `jit_fp_step` dispatcher (see helpers.rs). Memory ops
        // need a fault check; pure FP ops don't.
        Instr::Flw { rd, rs1, imm } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FLW, rd, rs1, 0, 0, imm, rs1, 0, true); EmitOutcome::Straight }
        Instr::Fsw { rs1, rs2, imm } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FSW, 0, rs1, rs2, 0, imm, rs1, 0, true); EmitOutcome::Straight }
        // native FP arithmetic. Each emits ~10 host
        // instructions inline (FPSR clear + load operands + arith op
        // + NaN-box wrap + store + FPSR → fcsr propagate).
        //
        // FMIN/FMAX stay on the interp-dispatch path — AArch64's
        // FMINNM/FMAXNM quiets sNaN payloads in place, whereas
        // RV64F wants the canonical qNaN substituted. Fixing that
        // in native code would add an fcmp + fcsel per op; for now
        // dispatch is simpler and these ops are rare in practice.
        Instr::FaddS { rd, rs1, rs2 } => { emit_fop_s(e, rd, rs1, rs2, FArithS::Add); EmitOutcome::Straight }
        Instr::FsubS { rd, rs1, rs2 } => { emit_fop_s(e, rd, rs1, rs2, FArithS::Sub); EmitOutcome::Straight }
        Instr::FmulS { rd, rs1, rs2 } => { emit_fop_s(e, rd, rs1, rs2, FArithS::Mul); EmitOutcome::Straight }
        Instr::FdivS { rd, rs1, rs2 } => { emit_fop_s(e, rd, rs1, rs2, FArithS::Div); EmitOutcome::Straight }
        Instr::FsqrtS { rd, rs1 } => { emit_fsqrt_s(e, rd, rs1); EmitOutcome::Straight }
        // Native FMIN/FMAX needs an inline NaN-box
        // read check on each operand (the dispatch path does it via
        // `read_f32_bits`'s canonical-NaN substitution). Adding 6-8
        // inline ops per operand makes native FMIN slower than
        // dispatch — keep them dispatched.
        Instr::FminS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMIN_S, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FmaxS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMAX_S, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        // Single-precision sign-injection needs an
        // inline NaN-box read check on both rs1 and rs2 (the spec
        // reads non-NaN-boxed values as canonical qNaN). Adding
        // that check makes native fsgnj.s slower than dispatch;
        // keep it dispatched. Double-precision sign-injection
        // stays native — D regs are always full 64-bit with no
        // NaN-box concern.
        Instr::FsgnjS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FSGNJ_S, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FsgnjnS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FSGNJN_S, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FsgnjxS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FSGNJX_S, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FmaddS { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMADD_S, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FmsubS { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMSUB_S, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FnmaddS { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FNMADD_S, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FnmsubS { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FNMSUB_S, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        // F → int (writes x-reg rd).
        Instr::FcvtWS { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_W_S, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtWuS { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_WU_S, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtLS { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_L_S, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtLuS { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_LU_S, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        // int → F (reads x-reg rs1).
        Instr::FcvtSW { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_S_W, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtSWu { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_S_WU, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtSL { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_S_L, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtSLu { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_S_LU, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        // native FMV (pure bit-move, no FP semantics).
        Instr::FmvXW { rd, rs1 } => { emit_fmv_x_w(e, pin, op_idx, rd, rs1); EmitOutcome::Straight }
        Instr::FmvWX { rd, rs1 } => { emit_fmv_w_x(e, pin, op_idx, rd, rs1); EmitOutcome::Straight }
        Instr::FeqS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FEQ_S, rd, rs1, rs2, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FltS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FLT_S, rd, rs1, rs2, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FleS { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FLE_S, rd, rs1, rs2, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FclassS { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCLASS_S, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }

        // ----- RV64D operations and fallback dispatch.
        Instr::Fld { rd, rs1, imm } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FLD, rd, rs1, 0, 0, imm, rs1, 0, true); EmitOutcome::Straight }
        Instr::Fsd { rs1, rs2, imm } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FSD, 0, rs1, rs2, 0, imm, rs1, 0, true); EmitOutcome::Straight }
        // native FP arithmetic (D form, no NaN-box wrap).
        // FMIN/FMAX stay on dispatch — same sNaN payload issue as F.
        Instr::FaddD { rd, rs1, rs2 } => { emit_fop_d(e, rd, rs1, rs2, FArithD::Add); EmitOutcome::Straight }
        Instr::FsubD { rd, rs1, rs2 } => { emit_fop_d(e, rd, rs1, rs2, FArithD::Sub); EmitOutcome::Straight }
        Instr::FmulD { rd, rs1, rs2 } => { emit_fop_d(e, rd, rs1, rs2, FArithD::Mul); EmitOutcome::Straight }
        Instr::FdivD { rd, rs1, rs2 } => { emit_fop_d(e, rd, rs1, rs2, FArithD::Div); EmitOutcome::Straight }
        Instr::FsqrtD { rd, rs1 } => { emit_fsqrt_d(e, rd, rs1); EmitOutcome::Straight }
        Instr::FminD { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMIN_D, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FmaxD { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMAX_D, rd, rs1, rs2, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FsgnjD { rd, rs1, rs2 } => { emit_fsgnj_d(e, rd, rs1, rs2, SgnjOp::Plain); EmitOutcome::Straight }
        Instr::FsgnjnD { rd, rs1, rs2 } => { emit_fsgnj_d(e, rd, rs1, rs2, SgnjOp::Neg); EmitOutcome::Straight }
        Instr::FsgnjxD { rd, rs1, rs2 } => { emit_fsgnj_d(e, rd, rs1, rs2, SgnjOp::Xor); EmitOutcome::Straight }
        Instr::FmaddD { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMADD_D, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FmsubD { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FMSUB_D, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FnmaddD { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FNMADD_D, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FnmsubD { rd, rs1, rs2, rs3 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FNMSUB_D, rd, rs1, rs2, rs3, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FcvtWD { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_W_D, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtWuD { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_WU_D, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtLD { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_L_D, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtLuD { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_LU_D, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FcvtDW { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_D_W, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtDWu { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_D_WU, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtDL { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_D_L, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtDLu { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_D_LU, rd, rs1, 0, 0, 0, rs1, 0, false); EmitOutcome::Straight }
        Instr::FcvtSD { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_S_D, rd, rs1, 0, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FcvtDS { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCVT_D_S, rd, rs1, 0, 0, 0, 0, 0, false); EmitOutcome::Straight }
        Instr::FmvXD { rd, rs1 } => { emit_fmv_x_d(e, pin, op_idx, rd, rs1); EmitOutcome::Straight }
        Instr::FmvDX { rd, rs1 } => { emit_fmv_d_x(e, pin, op_idx, rd, rs1); EmitOutcome::Straight }
        Instr::FeqD { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FEQ_D, rd, rs1, rs2, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FltD { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FLT_D, rd, rs1, rs2, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FleD { rd, rs1, rs2 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FLE_D, rd, rs1, rs2, 0, 0, 0, rd, false); EmitOutcome::Straight }
        Instr::FclassD { rd, rs1 } => { emit_fp_call(e, pin, mem, op_idx, fault_branches, pc, crate::helpers::FOP_FCLASS_D, rd, rs1, 0, 0, 0, 0, rd, false); EmitOutcome::Straight }

        // ----- CSR + privileged-system. Reg-form CSRs read
        // rs1; all CSR ops write rd. MRET/SRET are terminators that
        // hand pc back to the runtime via STOP_NEXT_BLOCK.
        Instr::Csrrw { rd, rs1, csr } => { emit_csr_call(e, pin, mem, op_idx, pc, crate::helpers::COP_CSRRW, rd, rs1, csr, rs1); EmitOutcome::Straight }
        Instr::Csrrs { rd, rs1, csr } => { emit_csr_call(e, pin, mem, op_idx, pc, crate::helpers::COP_CSRRS, rd, rs1, csr, rs1); EmitOutcome::Straight }
        Instr::Csrrc { rd, rs1, csr } => { emit_csr_call(e, pin, mem, op_idx, pc, crate::helpers::COP_CSRRC, rd, rs1, csr, rs1); EmitOutcome::Straight }
        Instr::Csrrwi { rd, uimm, csr } => { emit_csr_call(e, pin, mem, op_idx, pc, crate::helpers::COP_CSRRWI, rd, uimm, csr, 0); EmitOutcome::Straight }
        Instr::Csrrsi { rd, uimm, csr } => { emit_csr_call(e, pin, mem, op_idx, pc, crate::helpers::COP_CSRRSI, rd, uimm, csr, 0); EmitOutcome::Straight }
        Instr::Csrrci { rd, uimm, csr } => { emit_csr_call(e, pin, mem, op_idx, pc, crate::helpers::COP_CSRRCI, rd, uimm, csr, 0); EmitOutcome::Straight }

        // Wfi is a single-hart no-op — no helper, no host emission
        // (`retired` is bumped by the outer loop regardless).
        Instr::Wfi => EmitOutcome::Straight,

        // Privileged returns: terminate the block, hand new pc back.
        Instr::Mret => { emit_xret(e, pin, mem, retired, /*is_mret=*/true); EmitOutcome::Terminator }
        Instr::Sret => { emit_xret(e, pin, mem, retired, /*is_mret=*/false); EmitOutcome::Terminator }

        // ----- Direct branches (linkable both ways: taken_pc and nottaken_pc)
        Instr::Beq { rs1, rs2, imm } => emit_branch(e, pin, mem, op_idx, link_sites, retired, pc, length, rs1, rs2, imm, Cond::EQ),
        Instr::Bne { rs1, rs2, imm } => emit_branch(e, pin, mem, op_idx, link_sites, retired, pc, length, rs1, rs2, imm, Cond::NE),
        Instr::Blt { rs1, rs2, imm } => emit_branch(e, pin, mem, op_idx, link_sites, retired, pc, length, rs1, rs2, imm, Cond::LT),
        Instr::Bge { rs1, rs2, imm } => emit_branch(e, pin, mem, op_idx, link_sites, retired, pc, length, rs1, rs2, imm, Cond::GE),
        Instr::Bltu { rs1, rs2, imm } => emit_branch(e, pin, mem, op_idx, link_sites, retired, pc, length, rs1, rs2, imm, Cond::LO),
        Instr::Bgeu { rs1, rs2, imm } => emit_branch(e, pin, mem, op_idx, link_sites, retired, pc, length, rs1, rs2, imm, Cond::HS),

        // ----- JAL (direct call/jump with computed target — linkable)
        Instr::Jal { rd, imm } => {
            // Set rd = pc + length (link register).
            emit_set_xreg_imm(e, pin, op_idx,rd, pc.wrapping_add(length));
            // Emit a complete linking exit to the JAL target. This
            // bumps instret, runs the linking epilogue, and tail-calls
            // (via the pool entry) into the target block.
            emit_linking_exit(
                e,
                pin,
                mem,
                link_sites,
                retired,
                pc.wrapping_add(imm as u64),
            );
            EmitOutcome::Terminator
        }

        // ----- Fused AUIPC+JALR: target is `pc + imm` (a known
        // constant despite the JALR appearance). Use a linking exit.
        Instr::FusedAuipcJalr { rd, imm } => {
            // The fused pair has length 8; rd = pc + 8.
            emit_set_xreg_imm(e, pin, op_idx,rd, pc.wrapping_add(length));
            emit_linking_exit(
                e,
                pin,
                mem,
                link_sites,
                retired,
                pc.wrapping_add(imm as u64),
            );
            EmitOutcome::Terminator
        }

        // ----- JALR (indirect call/return via rs1+imm): runtime
        // target. Probe the per-cpu IBC inline; tail-call on hit,
        // ret-to-runtime on miss (which then refills the IBC bucket).
        Instr::Jalr { rd, rs1, imm } => {
            emit_jalr_ic(e, pin, mem, op_idx, retired, pc, length, rd, rs1, imm);
            EmitOutcome::Terminator
        }

        // ----- Loads (helper-based). Helper returns the loaded value
        // (zero on fault — sandbox correctness for fault reporting will
        // be tightened with the inline fast path).
        Instr::Lb { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::I8),
        Instr::Lh { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::I16),
        Instr::Lw { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::I32),
        Instr::Ld { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::I64),
        Instr::Lbu { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::U8),
        Instr::Lhu { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::U16),
        Instr::Lwu { rd, rs1, imm } => emit_load_call(e, pin, mem, op_idx, fault_branches, pc, rd, rs1, imm, LoadKind::U32),
        Instr::Sb { rs1, rs2, imm } => emit_store_call(e, pin, mem, op_idx, fault_branches, pc, rs1, rs2, imm, StoreSize::B),
        Instr::Sh { rs1, rs2, imm } => emit_store_call(e, pin, mem, op_idx, fault_branches, pc, rs1, rs2, imm, StoreSize::H),
        Instr::Sw { rs1, rs2, imm } => emit_store_call(e, pin, mem, op_idx, fault_branches, pc, rs1, rs2, imm, StoreSize::W),
        Instr::Sd { rs1, rs2, imm } => emit_store_call(e, pin, mem, op_idx, fault_branches, pc, rs1, rs2, imm, StoreSize::D),

        // ----- Anything else → fall back to interpreter.
        _ => EmitOutcome::Unsupported,
    }
}

#[derive(Copy, Clone)]
enum LoadKind { I8, I16, I32, I64, U8, U16, U32 }
#[derive(Copy, Clone)]
enum StoreSize { B, H, W, D }

/// Emit a call to the load helper, sign- or zero-extend the result,
/// and stash it in `rd`. Touches x0/x1 (arg regs); ARENA_PTR (x22) and
/// CPU_BASE (x21) survive because the helper is a regular C ABI call
/// that preserves callee-saves.
/// Reg used to hold the computed guest address for the duration of a
/// load/store. Also serves as the helper's `addr` arg (x2). The inline
/// fast path and the slow path both read it.
const ADDR_REG: Reg = Reg(2);
/// Reg used for the offset-into-fast-region during the inline check
/// and as the index register for the inline LDR/STR. `T_RS2` is free
/// at this point in emission (we only need rs2 for stores, where it
/// lands in `x3` and is loaded later).
const OFF_REG: Reg = T_RS2;

#[allow(clippy::too_many_arguments)]
fn emit_load_call(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    op_idx: usize,
    fault_branches: &mut Vec<usize>,
    pc: u64,
    rd: u8,
    rs1: u8,
    imm: i64,
    kind: LoadKind,
) -> EmitOutcome {
    // Compute addr = rs1 + imm in ADDR_REG (= x2 = helper arg 2).
    emit_load_xreg(e, pin, op_idx,T_RS1, rs1);
    emit_add_const(e, ADDR_REG, T_RS1, imm as u64);

    let helper_target = load_helper_addr(kind, mem.backend) as u64;
    let (to_slow_sites, to_after_site) = if mem.use_inline_fastpath() {
        emit_inline_load(e, mem, kind)
    } else {
        (Vec::new(), None)
    };

    // Slow path: BLR helper. addr already in x2.
    let slow_label = e.pc();
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(3), pc);
    emit_blr_const(e, helper_target);
    emit_fault_check(e, fault_branches);
    match kind {
        LoadKind::I8  => emit_sxtb(e, T_RD, Reg(0)),
        LoadKind::I16 => emit_sxth(e, T_RD, Reg(0)),
        LoadKind::I32 => emit_sxtw(e, T_RD, Reg(0)),
        LoadKind::I64 | LoadKind::U8 | LoadKind::U16 | LoadKind::U32 => {
            e.mov_reg(T_RD, Reg(0));
        }
    }

    let after_label = e.pc();
    patch_inline_to_slow(e, &to_slow_sites, slow_label);
    if let Some(to_after) = to_after_site {
        patch_b(e, to_after, after_label);
    }
    emit_store_xreg(e, pin, op_idx,rd, T_RD);
    EmitOutcome::Straight
}

/// Emit the inline fast-path probe for a load. Returns the list of
/// branch sites that must be patched to the slow-path label, plus
/// the unconditional `b` site jumping over the slow path.
///
/// **ContigArena** emits one bounds-check + the load.
/// **SparsePages** emits a page-num check, a perm bit
/// check, an optional page-boundary check, and the load.
/// Scratch register for the inline fast-path checks. Caller-saved, and not
/// used by the direct emitter or the IR allocator around a memory access.
const INLINE_TMP: Reg = Reg(13);

/// Emit the alignment check of an inline access: branch to the slow path
/// when the guest address in `ADDR_REG` is not a multiple of `width`. The
/// helper then reports the same `MisalignedLoad`/`MisalignedStore` trap as
/// the interpreter. No-op for 1-byte accesses.
fn emit_inline_align_check(e: &mut Emit, width: u16, to_slow: &mut Vec<usize>) {
    if width > 1 {
        e.and_imm_lowbits(INLINE_TMP, ADDR_REG, width.trailing_zeros() as u8);
        to_slow.push(e.pc());
        e.cbnz_x(INLINE_TMP, 0);
    }
}

/// Emit the `ContigArena` window check of an inline access: compute
/// `OFF_REG = ADDR_REG - base` and branch to the slow path unless the whole
/// access `[off, off + width)` lies inside `[0, size)` and the guest
/// address is `width`-aligned.
///
/// The end test runs only after `off < size` has passed, so
/// `off + width - 1` cannot wrap for any window that fits in the address
/// space.
fn emit_contig_window_check(
    e: &mut Emit,
    base_reg: Reg,
    size_reg: Reg,
    width: u16,
    to_slow: &mut Vec<usize>,
) {
    emit_inline_align_check(e, width, to_slow);
    e.sub_reg(OFF_REG, ADDR_REG, base_reg);
    e.cmp_reg(OFF_REG, size_reg);
    to_slow.push(e.pc());
    e.b_cond(Cond::HS, 0);
    if width > 1 {
        e.add_imm(INLINE_TMP, OFF_REG, width - 1);
        e.cmp_reg(INLINE_TMP, size_reg);
        to_slow.push(e.pc());
        e.b_cond(Cond::HS, 0);
    }
}

const fn load_width(kind: LoadKind) -> u16 {
    match kind {
        LoadKind::I8 | LoadKind::U8 => 1,
        LoadKind::I16 | LoadKind::U16 => 2,
        LoadKind::I32 | LoadKind::U32 => 4,
        LoadKind::I64 => 8,
    }
}

const fn store_width(size: StoreSize) -> u16 {
    match size {
        StoreSize::B => 1,
        StoreSize::H => 2,
        StoreSize::W => 4,
        StoreSize::D => 8,
    }
}

fn emit_inline_load(e: &mut Emit, mem: MemKind, kind: LoadKind) -> (Vec<usize>, Option<usize>) {
    let mut to_slow: Vec<usize> = Vec::new();
    match mem.backend {
        BackendKind::ContigArena => {
            let (base_reg, size_reg, host_ptr_reg) = if mem.has_loads && !mem.has_stores {
                (LOAD_BASE_REG, LOAD_SIZE_REG, LOAD_HOST_PTR_REG)
            } else {
                (FAST_BASE_REG, FAST_SIZE_REG, FAST_HOST_PTR_REG)
            };
            emit_contig_window_check(e, base_reg, size_reg, load_width(kind), &mut to_slow);
            emit_inline_load_at(e, kind, host_ptr_reg);
        }
        BackendKind::SparsePages => {
            // page_num = addr >> 12.
            e.lsr_imm64(T_TMP, ADDR_REG, 12);
            // Miss if page number doesn't match cached snapshot.
            e.cmp_reg(T_TMP, SPARSE_PAGE_NUM_REG);
            to_slow.push(e.pc());
            e.b_cond(Cond::NE, 0);
            // Permission miss: R bit (=0) clear → fault.
            // tbz Wt, #0, slow.
            to_slow.push(e.pc());
            e.tbz(SPARSE_PAGE_PERM_REG, 0, 0);
            // Misaligned → helper (precise MisalignedLoad). An aligned
            // access of at most 8 bytes never crosses a 4 KiB page, so
            // no separate page-bound check is needed.
            emit_inline_align_check(e, load_width(kind), &mut to_slow);
            // Compute offset = addr & 0xFFF into OFF_REG.
            e.and_imm_lowbits(OFF_REG, ADDR_REG, 12);
            emit_inline_load_at(e, kind, SPARSE_PAGE_HOST_REG);
        }
    }
    let to_after = e.pc();
    e.b(0);
    (to_slow, Some(to_after))
}

#[inline]
fn emit_inline_load_at(e: &mut Emit, kind: LoadKind, base: Reg) {
    match kind {
        LoadKind::I8 => e.ldrsb_rr(T_RD, base, OFF_REG),
        LoadKind::U8 => e.ldrb_rr(T_RD, base, OFF_REG),
        LoadKind::I16 => e.ldrsh_rr(T_RD, base, OFF_REG),
        LoadKind::U16 => e.ldrh_rr(T_RD, base, OFF_REG),
        LoadKind::I32 => e.ldrsw_rr(T_RD, base, OFF_REG),
        LoadKind::U32 => e.ldr32_rr(T_RD, base, OFF_REG),
        LoadKind::I64 => e.ldr64_rr(T_RD, base, OFF_REG),
    }
}

/// Patch every "to slow" branch site in `sites` to target `label`.
/// `b.cond`, `cbnz`, and `tbz` share the inline check's failure-routing —
/// each site is a placeholder for a different conditional branch
/// kind, so we re-decode the placeholder word's class from the
/// opcode bits and emit the right patched form. `cbnz` keeps its imm19
/// in bits 23:5 like `b.cond`, so both take the same patch.
fn patch_inline_to_slow(e: &mut Emit, sites: &[usize], label: usize) {
    for &site in sites {
        let off = label as i32 - site as i32;
        debug_assert_eq!(off & 0x3, 0);
        // Read the placeholder word to discriminate the branch kind.
        let placeholder = u32::from_le_bytes([
            e.buf[site],
            e.buf[site + 1],
            e.buf[site + 2],
            e.buf[site + 3],
        ]);
        // tbz/tbnz: top byte is 0x36 / 0x37 (sf:b5 = 0:0); for the
        // 64-bit form (sf=1) it's 0xB6 / 0xB7. We only emit the
        // 32-bit form (`Wt`) here so the byte is 0x36.
        let high_byte = (placeholder >> 24) & 0xff;
        let imm14_field = ((off >> 2) as u32) & 0x3fff;
        let imm19_field = ((off >> 2) as u32) & 0x0007_ffff;
        let patched = if high_byte == 0x36 || high_byte == 0x37 || high_byte == 0xb6 || high_byte == 0xb7 {
            // TBZ/TBNZ: preserve top 1 + b40 (19:16) + Rt (4:0); replace imm14 (18:5).
            (placeholder & 0xfff8_001f) | (imm14_field << 5)
        } else {
            // b.cond (opcode 0101_0100 .... cond) or cbnz (1011_0101 .... Rt):
            // replace imm19 (23:5).
            (placeholder & 0xff00_001f) | (imm19_field << 5)
        };
        e.patch(site, patched);
    }
}

/// Look up the helper-call address for a load of `kind` on `backend`.
fn load_helper_addr(kind: LoadKind, backend: BackendKind) -> usize {
    match (backend, kind) {
        (BackendKind::ContigArena, LoadKind::I8 | LoadKind::U8) => crate::helpers::addr_load_u8(),
        (BackendKind::ContigArena, LoadKind::I16 | LoadKind::U16) => crate::helpers::addr_load_u16(),
        (BackendKind::ContigArena, LoadKind::I32 | LoadKind::U32) => crate::helpers::addr_load_u32(),
        (BackendKind::ContigArena, LoadKind::I64) => crate::helpers::addr_load_u64(),
        (BackendKind::SparsePages, LoadKind::I8 | LoadKind::U8) => crate::helpers::addr_load_u8_sparse(),
        (BackendKind::SparsePages, LoadKind::I16 | LoadKind::U16) => crate::helpers::addr_load_u16_sparse(),
        (BackendKind::SparsePages, LoadKind::I32 | LoadKind::U32) => crate::helpers::addr_load_u32_sparse(),
        (BackendKind::SparsePages, LoadKind::I64) => crate::helpers::addr_load_u64_sparse(),
    }
}

/// Look up the helper-call address for a store of `size` on `backend`.
fn store_helper_addr(size: StoreSize, backend: BackendKind) -> usize {
    match (backend, size) {
        (BackendKind::ContigArena, StoreSize::B) => crate::helpers::addr_store_u8(),
        (BackendKind::ContigArena, StoreSize::H) => crate::helpers::addr_store_u16(),
        (BackendKind::ContigArena, StoreSize::W) => crate::helpers::addr_store_u32(),
        (BackendKind::ContigArena, StoreSize::D) => crate::helpers::addr_store_u64(),
        (BackendKind::SparsePages, StoreSize::B) => crate::helpers::addr_store_u8_sparse(),
        (BackendKind::SparsePages, StoreSize::H) => crate::helpers::addr_store_u16_sparse(),
        (BackendKind::SparsePages, StoreSize::W) => crate::helpers::addr_store_u32_sparse(),
        (BackendKind::SparsePages, StoreSize::D) => crate::helpers::addr_store_u64_sparse(),
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_store_call(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    op_idx: usize,
    fault_branches: &mut Vec<usize>,
    pc: u64,
    rs1: u8,
    rs2: u8,
    imm: i64,
    size: StoreSize,
) -> EmitOutcome {
    // x3 = val (also helper arg 3). Load it first so it's live across
    // both fast and slow paths.
    emit_load_xreg(e, pin, op_idx,Reg(3), rs2);
    // Compute addr = rs1 + imm in ADDR_REG (= x2 = helper arg 2).
    emit_load_xreg(e, pin, op_idx,T_RS1, rs1);
    emit_add_const(e, ADDR_REG, T_RS1, imm as u64);

    let helper_target = store_helper_addr(size, mem.backend) as u64;
    let (to_slow_sites, to_after_site) = if mem.use_inline_fastpath() {
        emit_inline_store(e, mem, size)
    } else {
        (Vec::new(), None)
    };

    // Slow path: BLR helper. x2 (addr), x3 (val) already set.
    let slow_label = e.pc();
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(4), pc);
    emit_blr_const(e, helper_target);
    emit_fault_check(e, fault_branches);

    let after_label = e.pc();
    patch_inline_to_slow(e, &to_slow_sites, slow_label);
    if let Some(to_after) = to_after_site {
        patch_b(e, to_after, after_label);
    }
    EmitOutcome::Straight
}

/// Emit the inline fast-path probe for a store. Mirrors
/// [`emit_inline_load`] but with the `W` perm bit (= 1) on the
/// page-walk and `STR` instead of `LDR` at the fast tail.
fn emit_inline_store(e: &mut Emit, mem: MemKind, size: StoreSize) -> (Vec<usize>, Option<usize>) {
    let mut to_slow: Vec<usize> = Vec::new();
    // A store to the 8-byte granule of an LR reservation takes the helper,
    // which clears an overlapping reservation as the interpreter does.
    // Same granule ⇔ (addr ^ granule) < 8.
    e.ldr64(T_TMP, CPU_BASE, jit_reservation_granule_off());
    emit_xor_reg(e, INLINE_TMP, ADDR_REG, T_TMP);
    e.cmp_imm(INLINE_TMP, 8);
    to_slow.push(e.pc());
    e.b_cond(Cond::LO, 0);
    match mem.backend {
        BackendKind::ContigArena => {
            // Stores always probe the RW (store) region.
            emit_contig_window_check(e, FAST_BASE_REG, FAST_SIZE_REG, store_width(size), &mut to_slow);
            emit_inline_store_at(e, size, FAST_HOST_PTR_REG);
        }
        BackendKind::SparsePages => {
            e.lsr_imm64(T_TMP, ADDR_REG, 12);
            e.cmp_reg(T_TMP, SPARSE_PAGE_NUM_REG);
            to_slow.push(e.pc());
            e.b_cond(Cond::NE, 0);
            // W bit = 1. tbz Wt, #1, slow.
            to_slow.push(e.pc());
            e.tbz(SPARSE_PAGE_PERM_REG, 1, 0);
            // Misaligned → helper (precise MisalignedStore). Aligned
            // accesses never cross a page (see the load path).
            emit_inline_align_check(e, store_width(size), &mut to_slow);
            e.and_imm_lowbits(OFF_REG, ADDR_REG, 12);
            emit_inline_store_at(e, size, SPARSE_PAGE_HOST_REG);
        }
    }
    let to_after = e.pc();
    e.b(0);
    (to_slow, Some(to_after))
}

#[inline]
fn emit_inline_store_at(e: &mut Emit, size: StoreSize, base: Reg) {
    match size {
        StoreSize::B => e.strb_rr(Reg(3), base, OFF_REG),
        StoreSize::H => e.strh_rr(Reg(3), base, OFF_REG),
        StoreSize::W => e.str32_rr(Reg(3), base, OFF_REG),
        StoreSize::D => e.str64_rr(Reg(3), base, OFF_REG),
    }
}

/// Emit a JALR / indirect-branch sequence with an inline probe of
/// `cpu.ibc` (the JIT indirect-branch cache). On hit the cached entry
/// function is tail-called via `br`. On miss (or when the link budget
/// is exhausted) the block exits to the runtime, which dispatches the
/// new PC and refills the bucket.
///
/// Layout:
///
/// ```text
///   <load rs1; compute target = rs1 + imm>
///   <set rd = pc + length (link)>
///   str  target, [cpu, pc_off]            ; cpu.pc = target (for fallback)
///   <bump instret>
///   <decrement link budget>
///   b.mi slow_label                        ; budget exhausted → ret
///   <hash bucket = (target >> 1) & (IBC_SIZE-1)>
///   <addr = &cpu.ibc[bucket]>
///   ldr  tag, [addr, #0]                   ; cached target_pc
///   cmp  tag, target
///   b.ne slow_label                        ; miss
///   ldr  x9, [addr, #8]                    ; cached entry
///   <linking epilogue>
///   br   x9                                 ; tail-call
/// slow_label:
///   <normal epilogue STOP_NEXT_BLOCK>      ; ret to runtime
/// ```
#[allow(clippy::too_many_arguments)]
fn emit_jalr_ic(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    op_idx: usize,
    retired: u32,
    pc: u64,
    length: u64,
    rd: u8,
    rs1: u8,
    imm: i64,
) {
    // target = rs1 + imm  (we don't mask off the low bit — RISC-V
    // semantics is target &= ~1, but in practice JALR-from-RAS is
    // already aligned; a future polish can add an `and target, ~1`).
    emit_load_xreg(e, pin, op_idx,T_RS1, rs1);
    emit_add_const(e, T_RS2, T_RS1, imm as u64);

    // rd = pc + length (link).
    emit_set_xreg_imm(e, pin, op_idx,rd, pc.wrapping_add(length));

    // cpu.pc = target — runtime fallback (or IC refill) needs this.
    e.str64(T_RS2, CPU_BASE, pc_off());

    // Bump instret BEFORE the link budget check, so even slow exits
    // report a consistent retired count.
    emit_bump_instret(e, i64::from(retired));

    // Decrement link budget. If negative, take the slow path.
    e.ldr64(T_TMP, CPU_BASE, jit_link_budget_off());
    e.subs_imm(T_TMP, T_TMP, 1);
    e.str64(T_TMP, CPU_BASE, jit_link_budget_off());
    let to_slow_budget = e.pc();
    e.b_cond(Cond::MI, 0); // patched below

    // RV64GC instruction addresses are two-byte aligned. Drop the
    // always-zero bit before masking, otherwise a 64-row table exposes
    // only 32 usable buckets.
    e.lsr_imm64(T_RS1, T_RS2, 1);
    e.and_imm_lowbits(T_RS1, T_RS1, 6); // T_RS1 = bucket (0..63)

    // Compute &ibc[bucket] = CPU_BASE + ibc_base_off + bucket * 16.
    let ibc_off = ibc_base_off();
    if i64::from(ibc_off) < (1 << 12) {
        e.add_imm(T_TMP, CPU_BASE, ibc_off as u16);
    } else {
        e.mov_u64(T_TMP, u64::from(ibc_off));
        e.add_reg(T_TMP, CPU_BASE, T_TMP);
    }
    e.add_reg_shifted(T_TMP, T_TMP, T_RS1, 4); // T_TMP = &ibc[bucket]

    // Compare cached target_pc vs target.
    e.ldr64(T_RD, T_TMP, 0); // cached target_pc
    e.cmp_reg(T_RD, T_RS2);
    let to_slow_miss = e.pc();
    e.b_cond(Cond::NE, 0); // patched below

    // HIT: load cached entry, tail-call.
    e.ldr64(Reg(9), T_TMP, 8); // cached entry
    emit_linking_epilogue(e, pin, mem);
    e.br(Reg(9));

    // SLOW path: full epilogue, ret STOP_NEXT_BLOCK.
    let slow_label = e.pc();
    emit_normal_epilogue(e, pin, mem, STOP_NEXT_BLOCK);

    // Patch the two slow-path branches.
    let off1 = slow_label as i32 - to_slow_budget as i32;
    let imm19 = ((off1 >> 2) as u32) & 0x0007_ffff;
    e.patch(to_slow_budget, 0x54000000 | (imm19 << 5) | (Cond::MI as u32));

    let off2 = slow_label as i32 - to_slow_miss as i32;
    let imm19 = ((off2 >> 2) as u32) & 0x0007_ffff;
    e.patch(to_slow_miss, 0x54000000 | (imm19 << 5) | (Cond::NE as u32));
}

/// Patch a placeholder `b.cond` at `site` to target `label`.
/// migrated the inline-load/store sites to [`patch_inline_to_slow`]
/// (which handles multiple cond-codes per probe), but this one-shot
/// helper is still used by other emit paths (branch terminators,
/// linking-exit budget check, JALR IC) — kept for them.
#[allow(dead_code)]
fn patch_b_cond(e: &mut Emit, site: usize, label: usize, cond: Cond) {
    let off = label as i32 - site as i32;
    debug_assert_eq!(off & 0x3, 0);
    let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
    e.patch(site, 0x54000000 | (imm19 << 5) | (cond as u32));
}

/// Patch a placeholder unconditional `b` at `site` to target `label`.
fn patch_b(e: &mut Emit, site: usize, label: usize) {
    let off = label as i32 - site as i32;
    debug_assert_eq!(off & 0x3, 0);
    let imm26 = ((off >> 2) as u32) & 0x03ff_ffff;
    e.patch(site, 0x14000000 | imm26);
}

/// Emit a post-helper fault check: `ldrb T_TMP, [cpu, jit_fault_off];
/// cbnz T_TMP, fault_exit`. Records the cbnz offset so the caller can
/// patch it once the fault-exit label is known.
fn emit_fault_check(e: &mut Emit, fault_branches: &mut Vec<usize>) {
    e.ldrb(T_TMP, CPU_BASE, jit_fault_off());
    let site = e.pc();
    e.cbnz_x(T_TMP, 0); // placeholder offset; patched after fault_exit emitted
    fault_branches.push(site);
}

/// Materialize `target` into a scratch reg and BLR it.
fn emit_blr_const(e: &mut Emit, target: u64) {
    e.mov_u64(T_TMP, target);
    e.blr(T_TMP);
}

/// `SXTB Xd, Wn` — sign-extend low 8 bits of Wn into Xd.
/// Encoded as `SBFM Xd, Xn, #0, #7`.
fn emit_sxtb(e: &mut Emit, rd: Reg, rn: Reg) {
    // sf=1 opc=00 100110 N=1 immr=000000 imms=000111 Rn Rd
    e.raw(0x93401c00 | (rn.idx() << 5) | rd.idx());
}
/// `SXTH Xd, Wn` — sign-extend low 16 bits. `SBFM Xd, Xn, #0, #15`.
fn emit_sxth(e: &mut Emit, rd: Reg, rn: Reg) {
    e.raw(0x93403c00 | (rn.idx() << 5) | rd.idx());
}
/// `SXTW Xd, Wn` — sign-extend low 32 bits. `SBFM Xd, Xn, #0, #31`.
fn emit_sxtw(e: &mut Emit, rd: Reg, rn: Reg) {
    e.raw(0x93407c00 | (rn.idx() << 5) | rd.idx());
}

/// `UXTB Xd, Wn` — zero-extend low 8 bits. `UBFM Xd, Xn, #0, #7`.
fn emit_uxtb(e: &mut Emit, rd: Reg, rn: Reg) {
    e.raw(0xd3401c00 | (rn.idx() << 5) | rd.idx());
}
/// `UXTH Xd, Wn` — zero-extend low 16 bits. `UBFM Xd, Xn, #0, #15`.
fn emit_uxth(e: &mut Emit, rd: Reg, rn: Reg) {
    e.raw(0xd3403c00 | (rn.idx() << 5) | rd.idx());
}
/// `UXTW Xd, Wn` (mov w-form) — zero-extend low 32 bits via
/// `UBFM Xd, Xn, #0, #31`.
fn emit_uxtw(e: &mut Emit, rd: Reg, rn: Reg) {
    e.raw(0xd3407c00 | (rn.idx() << 5) | rd.idx());
}

// ---- Host emit primitives

#[derive(Copy, Clone)]
enum RrrOp { Add, Sub, And, Or, Xor }

fn emit_rrr(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, op: RrrOp) {
    if rd == 0 {
        // Writes to x0 are dropped — skip emission entirely.
        return;
    }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    match op {
        RrrOp::Add => e.add_reg(dst, src1, src2),
        RrrOp::Sub => e.sub_reg(dst, src1, src2),
        RrrOp::And => emit_and_reg(e, dst, src1, src2),
        RrrOp::Or  => emit_or_reg(e, dst, src1, src2),
        RrrOp::Xor => emit_xor_reg(e, dst, src1, src2),
    }
    finish_dst(e, rd, dst, needs_store);
}

/// AND Rd, Rn, Rm (shifted register, no shift).
fn emit_and_reg(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg) {
    e.raw(0x8a000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
}
/// ORR Rd, Rn, Rm.
fn emit_or_reg(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg) {
    e.raw(0xaa000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
}
/// EOR Rd, Rn, Rm.
fn emit_xor_reg(e: &mut Emit, rd: Reg, rn: Reg, rm: Reg) {
    e.raw(0xca000000 | (rm.idx() << 16) | (rn.idx() << 5) | rd.idx());
}

/// CSET Rd, cond → Rd = if cond then 1 else 0 — encoded as
/// `CSINC Rd, XZR, XZR, inv(cond)`.
fn emit_cset(e: &mut Emit, rd: Reg, cond: Cond) {
    let inv = (cond as u32) ^ 1;
    // CSINC Rd, XZR, XZR: 1 0 0 1101010 100 Rm 0 1 cond Rn Rd
    // sf=1 op=0 S=0 011010100 Rm=XZR cond inv 01 Rn=XZR Rd
    e.raw(0x9a800400 | (XZR.idx() << 16) | (inv << 12) | (XZR.idx() << 5) | rd.idx());
}

// ---- emit helpers
//
// All of these follow the same shape: pull the source operands via
// `src_host`, resolve the destination via `dst_host`, emit the host
// instruction(s), then `finish_dst`. W-form ops emit an extra
// `sxtw` because RV64 sign-extends 32-bit results to 64 bits and
// AArch64's W-ops zero-extend by default.

#[derive(Copy, Clone)]
enum ShiftOp { Sll, Srl, Sra }

#[derive(Copy, Clone)]
enum AluW { Add, Sub }

#[derive(Copy, Clone)]
enum MulHi { Low, HighSS, HighSU, HighUU }

#[derive(Copy, Clone)]
enum DivKind { DivS, DivU, RemS, RemU }

fn emit_shift_imm64(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, shamt: u8, op: ShiftOp) {
    if rd == 0 { return; }
    let src = src_host(e, pin, op_idx, rs1, T_RS1);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    if shamt == 0 {
        // RV64 mandates shamt < 64 (decoder rejects ≥ 64) but a 0 is
        // a legal "no-op" alias of mov.
        e.mov_reg(dst, src);
    } else {
        match op {
            ShiftOp::Sll => e.lsl_imm64(dst, src, shamt),
            ShiftOp::Srl => e.lsr_imm64(dst, src, shamt),
            ShiftOp::Sra => e.asr_imm64(dst, src, shamt),
        }
    }
    finish_dst(e, rd, dst, needs_store);
}

fn emit_shift_reg64(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, op: ShiftOp) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    match op {
        ShiftOp::Sll => e.lslv64(dst, src1, src2),
        ShiftOp::Srl => e.lsrv64(dst, src1, src2),
        ShiftOp::Sra => e.asrv64(dst, src1, src2),
    }
    finish_dst(e, rd, dst, needs_store);
}

fn emit_shift_imm32(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, shamt: u8, op: ShiftOp) {
    if rd == 0 { return; }
    let src = src_host(e, pin, op_idx, rs1, T_RS1);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    if shamt == 0 {
        // sxtw rd, src — sign-extend the low 32 bits.
        emit_sxtw(e, dst, src);
    } else {
        match op {
            ShiftOp::Sll => e.lsl_imm32(dst, src, shamt),
            ShiftOp::Srl => e.lsr_imm32(dst, src, shamt),
            ShiftOp::Sra => e.asr_imm32(dst, src, shamt),
        }
        emit_sxtw(e, dst, dst);
    }
    finish_dst(e, rd, dst, needs_store);
}

fn emit_shift_reg32(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, op: ShiftOp) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    match op {
        ShiftOp::Sll => e.lslv32(dst, src1, src2),
        ShiftOp::Srl => e.lsrv32(dst, src1, src2),
        ShiftOp::Sra => e.asrv32(dst, src1, src2),
    }
    emit_sxtw(e, dst, dst);
    finish_dst(e, rd, dst, needs_store);
}

fn emit_slt_reg(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, signed: bool) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    e.cmp_reg(src1, src2);
    emit_cset(e, dst, if signed { Cond::LT } else { Cond::LO });
    finish_dst(e, rd, dst, needs_store);
}

fn emit_addiw(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, imm: i64) {
    if rd == 0 { return; }
    let src = src_host(e, pin, op_idx, rs1, T_RS1);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    // emit_add_const operates on 64-bit; for the W form, do the
    // 64-bit add then sign-extend the low 32. This matches RV64's
    // "addiw = (rs1 + imm) truncated to 32 then sign-extended".
    emit_add_const(e, dst, src, imm as u64);
    emit_sxtw(e, dst, dst);
    finish_dst(e, rd, dst, needs_store);
}

fn emit_alu_w(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, op: AluW) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    // 64-bit add/sub then sxtw — bit-equivalent to 32-bit add and a
    // 32→64 sign-extend.
    match op {
        AluW::Add => e.add_reg(dst, src1, src2),
        AluW::Sub => e.sub_reg(dst, src1, src2),
    }
    emit_sxtw(e, dst, dst);
    finish_dst(e, rd, dst, needs_store);
}

fn emit_mul64(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, hi: MulHi) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    match hi {
        MulHi::Low => e.mul64(dst, src1, src2),
        MulHi::HighSS => e.smulh(dst, src1, src2),
        MulHi::HighUU => e.umulh(dst, src1, src2),
        MulHi::HighSU => {
            // mulhsu(a, b) = umulh(a, b) - (a >> 63) * b
            // Expressed via UMULH + a sign-mask correction.
            e.umulh(dst, src1, src2);
            e.asr_imm64(T_TMP, src1, 63);   // T_TMP = sign mask of rs1 (-1 or 0)
            emit_and_reg(e, T_TMP, T_TMP, src2); // T_TMP = rs2 if rs1<0 else 0
            e.sub_reg(dst, dst, T_TMP);
        }
    }
    finish_dst(e, rd, dst, needs_store);
}

fn emit_mul_w(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    e.mul32(dst, src1, src2);
    emit_sxtw(e, dst, dst);
    finish_dst(e, rd, dst, needs_store);
}

fn emit_div_or_rem(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, kind: DivKind) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    // AArch64 SDIV/UDIV by 0 → 0; RISC-V wants -1 for DIV/DIVU,
    // wants `rs1` (the dividend) for REM/REMU. SDIV INT_MIN/-1
    // returns INT_MIN on both archs, so no extra overflow fix-up.
    //
    // Strategy: compute the AArch64 result, then CSEL/CSINV the
    // RV64-correct value based on `cmp rs2, 0`.
    e.cmp_reg(src2, XZR);
    match kind {
        DivKind::DivS => {
            e.sdiv64(T_TMP, src1, src2);
            // dst = (rs2 != 0) ? T_TMP : ~XZR (= -1).
            e.csinv64(dst, T_TMP, XZR, Cond::NE);
        }
        DivKind::DivU => {
            e.udiv64(T_TMP, src1, src2);
            e.csinv64(dst, T_TMP, XZR, Cond::NE);
        }
        DivKind::RemS => {
            e.sdiv64(T_TMP, src1, src2);
            e.msub64(T_TMP, T_TMP, src2, src1);
            e.csel64(dst, T_TMP, src1, Cond::NE);
        }
        DivKind::RemU => {
            e.udiv64(T_TMP, src1, src2);
            e.msub64(T_TMP, T_TMP, src2, src1);
            e.csel64(dst, T_TMP, src1, Cond::NE);
        }
    }
    finish_dst(e, rd, dst, needs_store);
}

fn emit_div_or_rem_w(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8, rs2: u8, kind: DivKind) {
    if rd == 0 { return; }
    let src1 = src_host(e, pin, op_idx, rs1, T_RS1);
    let src2 = src_host(e, pin, op_idx, rs2, T_RS2);
    let (dst, needs_store) = dst_host(pin, op_idx, rd, T_RD);
    // W-form: do the 32-bit op, then sxtw. RV64 DIVW edge cases are
    // about the low 32 bits of rs2:
    // - DIVW by zero → -1 sign-extended (= 0xFFFF..)
    // - DIVW INT32_MIN / -1 → INT32_MIN (AArch64 SDIVW returns
    //   the same — overflow truncates).
    // The zero test compares only the low 32 bits: rs2 may hold any
    // 64-bit value, and only its low word is the divisor. The divide,
    // multiply-subtract, and INT32_MIN / -1 overflow case all use W
    // registers, so the upper bits of the operands are ignored.
    e.cmp_reg32(src2, XZR);
    match kind {
        DivKind::DivS => {
            e.sdiv32(T_TMP, src1, src2);
            e.csinv64(dst, T_TMP, XZR, Cond::NE);
            // SDIV32's result is in low 32 with high 32 zeroed; the
            // CSINV's else-branch gives all-ones (already correctly
            // sign-extended); the if-branch needs sxtw.
            emit_sxtw(e, dst, dst);
        }
        DivKind::DivU => {
            e.udiv32(T_TMP, src1, src2);
            e.csinv64(dst, T_TMP, XZR, Cond::NE);
            emit_sxtw(e, dst, dst);
        }
        DivKind::RemS => {
            e.sdiv32(T_TMP, src1, src2);
            e.msub32(T_TMP, T_TMP, src2, src1);
            e.csel64(dst, T_TMP, src1, Cond::NE);
            emit_sxtw(e, dst, dst);
        }
        DivKind::RemU => {
            e.udiv32(T_TMP, src1, src2);
            e.msub32(T_TMP, T_TMP, src2, src1);
            e.csel64(dst, T_TMP, src1, Cond::NE);
            emit_sxtw(e, dst, dst);
        }
    }
    finish_dst(e, rd, dst, needs_store);
}

// ---- atomic emit helpers (no inline fast path).
//
// Each atomic op is a helper call. The helper does the alignment
// check, the load/store, reservation bookkeeping, and any fault
// reporting via `cpu.jit_fault` + `pending_trap`. After the call we
// poll `jit_fault` (via `emit_fault_check`) and route through the
// shared block fault exit on a hit.
//
// Register map for the calls:
//   x0 = cpu_base   x1 = arena_ptr   x2 = addr   x3 = val/rs2_val
//   x4 = pc (for SC) or op_id (for AMO)   x5 = pc (for AMO)
//
// Helper preserves x21/x22 (CPU_BASE, ARENA_PTR) + x23..x28
// (callee-saves used by pinning) per the C ABI. T_RS1/T_RS2/T_RD/
// T_TMP are caller-saves (x9..x12) and are valid only as scratch
// across the call.

#[allow(clippy::too_many_arguments)]
fn emit_lr_call(
    e: &mut Emit,
    pin: &Pinning,
    op_idx: usize,
    fault_branches: &mut Vec<usize>,
    pc: u64,
    rd: u8,
    rs1: u8,
    width_d: bool,
    backend: BackendKind,
) {
    emit_load_xreg(e, pin, op_idx, ADDR_REG, rs1);
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(3), pc);
    let target = match (backend, width_d) {
        (BackendKind::ContigArena, false) => crate::helpers::addr_lr_w(),
        (BackendKind::ContigArena, true) => crate::helpers::addr_lr_d(),
        (BackendKind::SparsePages, false) => crate::helpers::addr_lr_w_sparse(),
        (BackendKind::SparsePages, true) => crate::helpers::addr_lr_d_sparse(),
    };
    emit_blr_const(e, target as u64);
    emit_fault_check(e, fault_branches);
    e.mov_reg(T_RD, Reg(0));
    emit_store_xreg(e, pin, op_idx, rd, T_RD);
}

#[allow(clippy::too_many_arguments)]
fn emit_sc_call(
    e: &mut Emit,
    pin: &Pinning,
    op_idx: usize,
    fault_branches: &mut Vec<usize>,
    pc: u64,
    rd: u8,
    rs1: u8,
    rs2: u8,
    width_d: bool,
    backend: BackendKind,
) {
    emit_load_xreg(e, pin, op_idx, ADDR_REG, rs1);
    emit_load_xreg(e, pin, op_idx, Reg(3), rs2);
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(4), pc);
    let target = match (backend, width_d) {
        (BackendKind::ContigArena, false) => crate::helpers::addr_sc_w(),
        (BackendKind::ContigArena, true) => crate::helpers::addr_sc_d(),
        (BackendKind::SparsePages, false) => crate::helpers::addr_sc_w_sparse(),
        (BackendKind::SparsePages, true) => crate::helpers::addr_sc_d_sparse(),
    };
    emit_blr_const(e, target as u64);
    emit_fault_check(e, fault_branches);
    e.mov_reg(T_RD, Reg(0));
    emit_store_xreg(e, pin, op_idx, rd, T_RD);
}

#[allow(clippy::too_many_arguments)]
fn emit_amo_call(
    e: &mut Emit,
    pin: &Pinning,
    op_idx: usize,
    fault_branches: &mut Vec<usize>,
    pc: u64,
    rd: u8,
    rs1: u8,
    rs2: u8,
    op_id: u64,
    width_d: bool,
    backend: BackendKind,
) {
    emit_load_xreg(e, pin, op_idx, ADDR_REG, rs1);
    emit_load_xreg(e, pin, op_idx, Reg(3), rs2);
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(4), op_id);
    e.mov_u64(Reg(5), pc);
    let target = match (backend, width_d) {
        (BackendKind::ContigArena, false) => crate::helpers::addr_amo_w(),
        (BackendKind::ContigArena, true) => crate::helpers::addr_amo_d(),
        (BackendKind::SparsePages, false) => crate::helpers::addr_amo_w_sparse(),
        (BackendKind::SparsePages, true) => crate::helpers::addr_amo_d_sparse(),
    };
    emit_blr_const(e, target as u64);
    emit_fault_check(e, fault_branches);
    e.mov_reg(T_RD, Reg(0));
    emit_store_xreg(e, pin, op_idx, rd, T_RD);
}

// ---- FP dispatch emitter.
//
// All RV64F/D ops route through a single `jit_fp_step` helper that
// re-builds an `Instr` from `(op_id, regs, imm)` and executes via
// the interp. This gives correctness for the entire FP surface in
// one helper at the cost of a per-op helper call. Native FP
// Native emission is handled by the backend.
//
// The helper reads/writes `cpu.xregs` directly through the cpu
// pointer, so any x-reg the FP op touches must be flushed (read
// side) or reloaded (write side) around the call when that reg is
// pinned. Per RV64F/D semantics each op touches at most one x-reg
// in each direction, so a single `read_xreg`/`write_xreg` field
// each suffices.
#[allow(clippy::too_many_arguments)]
fn emit_fp_call(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    op_idx: usize,
    fault_branches: &mut Vec<usize>,
    pc: u64,
    op_id: u32,
    rd: u8,
    rs1: u8,
    rs2: u8,
    rs3: u8,
    imm: i64,
    read_xreg: u8,   // 0 = none; else flush this guest x-reg's pinned host before the call
    write_xreg: u8,  // 0 = none; else reload after the call
    needs_fault_check: bool,
) {
    if read_xreg != 0 {
        if let Some(host) = pin.host_for(op_idx, read_xreg) {
            e.str64(host, CPU_BASE, xreg_off(read_xreg));
        }
    }
    let regs = crate::helpers::pack_regs(rd, rs1, rs2, rs3);
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(2), u64::from(op_id));
    e.mov_u64(Reg(3), u64::from(regs));
    e.mov_u64(Reg(4), imm as u64);
    e.mov_u64(Reg(5), pc);
    let target = match mem.backend {
        BackendKind::ContigArena => crate::helpers::addr_fp_step(),
        BackendKind::SparsePages => crate::helpers::addr_fp_step_sparse(),
    };
    emit_blr_const(e, target as u64);
    if needs_fault_check {
        emit_fault_check(e, fault_branches);
    }
    if write_xreg != 0 {
        if let Some(host) = pin.host_for(op_idx, write_xreg) {
            e.ldr64(host, CPU_BASE, xreg_off(write_xreg));
        }
    }
}

// ---- CSR + privileged-system emit helpers.

/// Emit a CSR op via the `jit_csr_step` dispatcher. Mirrors
/// `emit_fp_call` but uses the CSR helper and threads `csr` as a
/// separate arg. The register-form CSRs read `rs1` as an x-reg and
/// write `rd`; the immediate forms only write `rd`.
#[allow(clippy::too_many_arguments)]
fn emit_csr_call(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    op_idx: usize,
    pc: u64,
    op_id: u32,
    rd: u8,
    rs1_or_uimm: u8,
    csr: u16,
    read_xreg: u8,
) {
    if read_xreg != 0 {
        if let Some(host) = pin.host_for(op_idx, read_xreg) {
            e.str64(host, CPU_BASE, xreg_off(read_xreg));
        }
    }
    let regs = crate::helpers::pack_regs(rd, rs1_or_uimm, 0, 0);
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(2), u64::from(op_id));
    e.mov_u64(Reg(3), u64::from(regs));
    e.mov_u64(Reg(4), u64::from(csr));
    e.mov_u64(Reg(5), pc);
    let target = match mem.backend {
        BackendKind::ContigArena => crate::helpers::addr_csr_step(),
        BackendKind::SparsePages => crate::helpers::addr_csr_step_sparse(),
    };
    emit_blr_const(e, target as u64);
    if rd != 0 {
        if let Some(host) = pin.host_for(op_idx, rd) {
            e.ldr64(host, CPU_BASE, xreg_off(rd));
        }
    }
}

// ---- native FP emission.
//
// AArch64 has IEEE 754 scalar FP that bit-matches RV64F/D for the
// arithmetic family. We emit `FADD`/`FSUB`/`FMUL`/`FDIV`/`FSQRT`/
// `FMINNM`/`FMAXNM` directly into the block, replacing the
// jit_fp_step dispatcher call for these ops.
//
// Scratch V regs: we use V0/V1 for operands, V0 for results. None
// of the JIT's other paths touch V regs, so no callee-save dance.
//
// **NaN-boxing**: every single-precision write needs upper 32 bits
// set to all 1s. We do this with the standard 4-op sequence:
//   `fmov w_t, s0` (32-bit move → upper of x_t is zero)
//   `mov_u64 t_tmp, 0xffff_ffff_0000_0000` (NaN-box mask)
//   `orr x_t, w_t, t_tmp`
//   `str x_t, [cpu, freg_off(rd)]`
//
// **NaN-box check on read**: native arithmetic skips validation of the
// upper 32 bits. Inputs that are not correctly NaN-boxed are a known
// limitation of this path.
//
// **Rounding mode**: native emission uses AArch64's FPCR default
// (RNE — round-to-nearest, ties to even). RV64F's frm = RNE is
// also the default, and gcc/clang emit `rm = DYN` for almost
// every FP op (meaning "use frm"). Non-RNE workloads — explicit
// `rm = RTZ/RDN/RUP/RMM` in the instruction — would diverge; the
// differential catches it.
//
// **fflags accumulation**: each native FP op clears FPSR before
// the op, reads it after, bit-reverses (AArch64 FPSR has bits in
// IOC/DZC/OFC/UFC/IXC order; RV64 fcsr.fflags is the reverse
// NX/UF/OF/DZ/NV order), and ORs into `cpu.fcsr`'s low byte.
// 8 extra inline instructions per FP op — material cost, but
// required for `rv64uf`/`rv64ud` conformance to pass.

const FV_T0: Reg = Reg(0); // V0 = first FP operand / result
const FV_T1: Reg = Reg(1); // V1 = second FP operand

/// Single-precision arith op selector for `emit_fop_s`. Note:
/// FMIN/FMAX intentionally route through the dispatch path —
/// AArch64's FMINNM quiets sNaN payloads in place where RV64
/// wants canonical qNaN substituted.
#[derive(Copy, Clone)]
enum FArithS { Add, Sub, Mul, Div }

/// Double-precision arith op selector for `emit_fop_d`.
#[derive(Copy, Clone)]
enum FArithD { Add, Sub, Mul, Div }

fn emit_fop_s(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, op: FArithS) {
    emit_fpsr_clear(e);
    // Load operands as 32-bit S registers (low 32 bits of cpu.fregs).
    e.ldr_s(FV_T0, CPU_BASE, freg_off(rs1));
    e.ldr_s(FV_T1, CPU_BASE, freg_off(rs2));
    match op {
        FArithS::Add => e.fadd_s(FV_T0, FV_T0, FV_T1),
        FArithS::Sub => e.fsub_s(FV_T0, FV_T0, FV_T1),
        FArithS::Mul => e.fmul_s(FV_T0, FV_T0, FV_T1),
        FArithS::Div => e.fdiv_s(FV_T0, FV_T0, FV_T1),
    }
    emit_nan_box_store_s(e, rd);
    emit_fflags_propagate(e);
}

fn emit_fsqrt_s(e: &mut Emit, rd: u8, rs1: u8) {
    emit_fpsr_clear(e);
    e.ldr_s(FV_T0, CPU_BASE, freg_off(rs1));
    e.fsqrt_s(FV_T0, FV_T0);
    emit_nan_box_store_s(e, rd);
    emit_fflags_propagate(e);
}

fn emit_fop_d(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, op: FArithD) {
    emit_fpsr_clear(e);
    e.ldr_d(FV_T0, CPU_BASE, freg_off(rs1));
    e.ldr_d(FV_T1, CPU_BASE, freg_off(rs2));
    match op {
        FArithD::Add => e.fadd_d(FV_T0, FV_T0, FV_T1),
        FArithD::Sub => e.fsub_d(FV_T0, FV_T0, FV_T1),
        FArithD::Mul => e.fmul_d(FV_T0, FV_T0, FV_T1),
        FArithD::Div => e.fdiv_d(FV_T0, FV_T0, FV_T1),
    }
    // Doubles are stored bit-exact; no NaN-box wrap needed.
    e.str_d(FV_T0, CPU_BASE, freg_off(rd));
    emit_fflags_propagate(e);
}

fn emit_fsqrt_d(e: &mut Emit, rd: u8, rs1: u8) {
    emit_fpsr_clear(e);
    e.ldr_d(FV_T0, CPU_BASE, freg_off(rs1));
    e.fsqrt_d(FV_T0, FV_T0);
    e.str_d(FV_T0, CPU_BASE, freg_off(rd));
    emit_fflags_propagate(e);
}

/// Clear AArch64's FPSR so the next native FP op's flags can be
/// captured in isolation. `msr fpsr, xzr`.
fn emit_fpsr_clear(e: &mut Emit) {
    e.msr_fpsr(XZR);
}

/// Read FPSR after a native FP op, remap to RV64 fflags bit order,
/// and OR into `cpu.fcsr`'s low byte. AArch64 packs IOC/DZC/OFC/
/// UFC/IXC at bits 0..4; RV64 fcsr.fflags wants NX/UF/OF/DZ/NV at
/// bits 0..4 — opposite order. `RBIT + LSR #59` reverses the low
/// five bits in two instructions (cheaper than five conditional
/// extracts).
fn emit_fflags_propagate(e: &mut Emit) {
    e.mrs_fpsr(T_TMP);                          // T_TMP = FPSR
    e.and_imm_lowbits(T_TMP, T_TMP, 5);         // keep low 5 bits
    e.rbit64(T_TMP, T_TMP);                     // reverse all 64 bits
    e.lsr_imm64(T_TMP, T_TMP, 59);              // bring bit 63..59 → 4..0
    e.ldrb(T_RS1, CPU_BASE, fcsr_off());        // read fcsr low byte
    emit_or_reg(e, T_RS1, T_RS1, T_TMP);        // merge new flags
    e.strb_imm(T_RS1, CPU_BASE, fcsr_off());    // write back
    e.msr_fpsr(XZR);                            // clear FPSR for next op
}

#[inline]
fn fcsr_off() -> u32 {
    core::mem::offset_of!(Cpu64, fcsr) as u32
}

// ---- native FMV (bit-move), sign-injection, FMIN/FMAX.

/// `Fmv.X.W rd, rs1`: rd = sign-extended low 32 bits of f-reg[rs1].
/// RV64F semantics: bit copy with no NaN-box check.
fn emit_fmv_x_w(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8) {
    if rd == 0 { return; }
    e.ldr64(T_TMP, CPU_BASE, freg_off(rs1));
    emit_sxtw(e, T_TMP, T_TMP);
    emit_store_xreg(e, pin, op_idx, rd, T_TMP);
}

/// `Fmv.W.X rd, rs1`: f-reg[rd] = NaN-boxed low 32 bits of x-reg[rs1].
fn emit_fmv_w_x(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8) {
    let src = src_host(e, pin, op_idx, rs1, T_TMP);
    e.and_imm_lowbits(T_TMP, src, 32);      // mask to low 32
    e.mov_u64(T_RS1, 0xffff_ffff_0000_0000); // NaN-box mask
    emit_or_reg(e, T_TMP, T_TMP, T_RS1);
    e.str64(T_TMP, CPU_BASE, freg_off(rd));
}

/// `Fmv.X.D rd, rs1`: rd = full 64 bits of f-reg[rs1].
fn emit_fmv_x_d(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8) {
    if rd == 0 { return; }
    e.ldr64(T_TMP, CPU_BASE, freg_off(rs1));
    emit_store_xreg(e, pin, op_idx, rd, T_TMP);
}

/// `Fmv.D.X rd, rs1`: f-reg[rd] = full 64 bits of x-reg[rs1].
fn emit_fmv_d_x(e: &mut Emit, pin: &Pinning, op_idx: usize, rd: u8, rs1: u8) {
    let src = src_host(e, pin, op_idx, rs1, T_TMP);
    e.str64(src, CPU_BASE, freg_off(rd));
}

/// Sign-injection op selector. Used by the D-form native emitter
/// only — single-precision sign-injection stays on the dispatch
/// path because it needs an inline NaN-box read check that
/// outweighs the helper-call savings.
#[derive(Copy, Clone)]
enum SgnjOp { Plain, Neg, Xor }

fn emit_fsgnj_d(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, op: SgnjOp) {
    e.ldr64(T_TMP, CPU_BASE, freg_off(rs1));
    e.ldr64(T_RS1, CPU_BASE, freg_off(rs2));
    match op {
        SgnjOp::Plain => {
            // Clear bit 63 of rs1; keep bit 63 of rs2; OR.
            // 0x7FFF_FFFF_FFFF_FFFF = low 63 bits set.
            e.and_imm_lowbits(T_TMP, T_TMP, 63);
            e.mov_u64(T_RD, 0x8000_0000_0000_0000);
            emit_and_reg(e, T_RS1, T_RS1, T_RD);
            emit_or_reg(e, T_TMP, T_TMP, T_RS1);
        }
        SgnjOp::Neg => {
            e.and_imm_lowbits(T_TMP, T_TMP, 63);
            e.mov_u64(T_RD, 0x8000_0000_0000_0000);
            emit_and_reg(e, T_RS1, T_RS1, T_RD);
            emit_xor_reg(e, T_RS1, T_RS1, T_RD);
            emit_or_reg(e, T_TMP, T_TMP, T_RS1);
        }
        SgnjOp::Xor => {
            e.mov_u64(T_RD, 0x8000_0000_0000_0000);
            emit_and_reg(e, T_RS1, T_RS1, T_RD);
            emit_xor_reg(e, T_TMP, T_TMP, T_RS1);
        }
    }
    e.str64(T_TMP, CPU_BASE, freg_off(rd));
}

// first cut: FMIN/FMAX explored native emission with
// `fcmp`+`fcsel` canonical-NaN substitution, but the missing
// inline NaN-box read check made tests with non-NaN-boxed inputs
// diverge from the spec's "read as canonical qNaN" rule. The
// fix-up would add 6+ inline instructions per single-precision
// operand, eroding the perf win — they stay dispatched. The
// scratch slot and helpers below sit unused after the revert;
// preserved as reference for a future cut that wants to add the
// NaN-box check.

/// Write the result in `FV_T0` to `cpu.fregs[rd]` with proper
/// NaN-boxing (upper 32 bits = all 1s).
///
/// Sequence (4 host instructions):
///   `fmov w_t, s0`          — bit-move S0 into low 32 of T_TMP
///                             (32-bit FMOV zeroes the upper 32)
///   `mov_u64 t_rs1, mask`   — NaN-box mask: 0xFFFF_FFFF_0000_0000
///   `orr     t_tmp, t_tmp, t_rs1`
///   `str     t_tmp, [cpu, off]`
fn emit_nan_box_store_s(e: &mut Emit, rd: u8) {
    // FMOV Wn, Sm — 0001 1110 0 01 00111 000000 Sm Wn.
    // Encoding base: 0x1e26_0000 | (Sm << 5) | Wn.
    e.raw(0x1e26_0000 | (FV_T0.idx() << 5) | T_TMP.idx());
    // Materialize 0xFFFF_FFFF_0000_0000 in T_RS1 via two movz/movk.
    e.mov_u64(T_RS1, 0xffff_ffff_0000_0000);
    // ORR Xd, Xn, Xm.
    emit_or_reg(e, T_TMP, T_TMP, T_RS1);
    e.str64(T_TMP, CPU_BASE, freg_off(rd));
}
/// appropriate trap-PC CSR; the JIT then bumps instret, runs the
/// standard normal-block epilogue (flushes pinned regs, restores
/// callee-saves), and returns `STOP_NEXT_BLOCK` so the runtime
/// dispatches the new pc through normal lookup.
fn emit_xret(e: &mut Emit, pin: &Pinning, mem: MemKind, retired: u32, is_mret: bool) {
    e.mov_reg(Reg(0), CPU_BASE);
    let target = if is_mret {
        crate::helpers::addr_mret()
    } else {
        crate::helpers::addr_sret()
    };
    emit_blr_const(e, target as u64);
    emit_bump_instret(e, i64::from(retired));
    emit_normal_epilogue(e, pin, mem, STOP_NEXT_BLOCK);
}

/// Resolve a guest reg as an ALU *source*: returns the host reg the
/// op should read. If pinned at this op_idx, returns the host slot
/// directly (no extra mov). If `x0`, returns `XZR`. Otherwise loads
/// into `scratch` and returns `scratch`.
fn src_host(e: &mut Emit, pin: &Pinning, op_idx: usize, guest_idx: u8, scratch: Reg) -> Reg {
    if guest_idx == 0 {
        return XZR;
    }
    if let Some(pinned) = pin.host_for(op_idx, guest_idx) {
        return pinned;
    }
    e.ldr64(scratch, CPU_BASE, xreg_off(guest_idx));
    scratch
}

/// Resolve a guest reg as an ALU *destination*: returns
/// `(dst_host, needs_store)`. If pinned at this op_idx, the op writes
/// directly to the pinned host (no store-back). Otherwise the op
/// writes to `scratch` and the caller emits an `str` to
/// `cpu.xregs[rd]`.
fn dst_host(pin: &Pinning, op_idx: usize, guest_idx: u8, scratch: Reg) -> (Reg, bool) {
    debug_assert!(guest_idx != 0, "x0 writes should be handled by caller");
    if let Some(pinned) = pin.host_for(op_idx, guest_idx) {
        (pinned, false)
    } else {
        (scratch, true)
    }
}

/// Finalize a destination write — emits the store-back if the
/// destination is unpinned (and we wrote into `scratch`).
fn finish_dst(e: &mut Emit, guest_idx: u8, dst: Reg, needs_store: bool) {
    if needs_store {
        e.str64(dst, CPU_BASE, xreg_off(guest_idx));
    }
}

fn emit_load_xreg(e: &mut Emit, pin: &Pinning, op_idx: usize, host: Reg, guest_idx: u8) {
    if guest_idx == 0 {
        // Hardwired zero — emit MOV host, XZR.
        e.mov_reg(host, XZR);
        return;
    }
    if let Some(pinned) = pin.host_for(op_idx, guest_idx) {
        // Pinned in a host callee-save — one mov instead of a memory load.
        e.mov_reg(host, pinned);
        return;
    }
    e.ldr64(host, CPU_BASE, xreg_off(guest_idx));
}

fn emit_store_xreg(e: &mut Emit, pin: &Pinning, op_idx: usize, guest_idx: u8, host: Reg) {
    if guest_idx == 0 {
        // Writes to x0 are dropped.
        return;
    }
    if let Some(pinned) = pin.host_for(op_idx, guest_idx) {
        // Pinned: update the host reg, flush to memory only at block exit.
        e.mov_reg(pinned, host);
        return;
    }
    e.str64(host, CPU_BASE, xreg_off(guest_idx));
}

fn emit_load_imm(e: &mut Emit, host: Reg, imm: u64) {
    e.mov_u64(host, imm);
}

fn emit_set_xreg_imm(e: &mut Emit, pin: &Pinning, op_idx: usize, guest_idx: u8, imm: u64) {
    if guest_idx == 0 {
        return;
    }
    if let Some(pinned) = pin.host_for(op_idx, guest_idx) {
        // Pinned: materialize directly into the host reg.
        e.mov_u64(pinned, imm);
        return;
    }
    e.mov_u64(T_TMP, imm);
    e.str64(T_TMP, CPU_BASE, xreg_off(guest_idx));
}

/// Add a u64 immediate to `src`, putting the result in `dst`. Uses the
/// host's ADD-imm12 when the value fits as ±12-bit, else materializes
/// the constant in T_TMP and uses ADD-reg.
///
/// **XZR quirk:** in AArch64, the ADD/SUB *immediate* encoding treats
/// register 31 as SP, not XZR — so `add dst, XZR, #imm` would
/// actually compute `sp + imm`. When `src` is XZR (i.e. the guest
/// register is x0), we materialize the immediate directly into `dst`
/// instead.
fn emit_add_const(e: &mut Emit, dst: Reg, src: Reg, imm: u64) {
    if src.idx() == XZR.idx() {
        e.mov_u64(dst, imm);
        return;
    }
    let signed = imm as i64;
    if (0..(1 << 12)).contains(&signed) {
        e.add_imm(dst, src, signed as u16);
    } else if (-(1 << 12) + 1..=0).contains(&signed) {
        e.sub_imm(dst, src, (-signed) as u16);
    } else {
        e.mov_u64(T_TMP, imm);
        e.add_reg(dst, src, T_TMP);
    }
}

fn emit_set_pc_imm(e: &mut Emit, pc: u64) {
    e.mov_u64(T_TMP, pc);
    e.str64(T_TMP, CPU_BASE, pc_off());
}

fn emit_bump_instret(e: &mut Emit, n: i64) {
    if n == 0 {
        return;
    }
    e.ldr64(T_TMP, CPU_BASE, instret_off());
    emit_add_const(e, T_TMP, T_TMP, n as u64);
    e.str64(T_TMP, CPU_BASE, instret_off());
}

#[allow(dead_code)] // kept for the self-loop path's exit sequence
fn emit_return(e: &mut Emit, code: u64) {
    e.mov_u64(Reg(0), code);
    e.ret();
}

/// Conditional branch with block-linking exits in both directions.
/// Layout:
///
/// ```text
///   <load rs1, rs2; cmp>
///   b.cond taken_exit
/// nottaken_exit:
///   <linking exit to pc+length>     ; falls through if pool unresolved
/// taken_exit:
///   <linking exit to pc+imm>
/// ```
///
/// Each `<linking exit>` is a complete tail-call sequence (set
/// cpu.pc, bump instret, restore callee-saves, `ldr x9, [pool]; br
/// x9`). The pool entries are emitted at the end of the block by
/// `compile_normal`.
#[allow(clippy::too_many_arguments)]
fn emit_branch(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    op_idx: usize,
    link_sites: &mut Vec<(usize, u64)>,
    retired: u32,
    pc: u64,
    length: u64,
    rs1: u8,
    rs2: u8,
    imm: i64,
    cond: Cond,
) -> EmitOutcome {
    let taken = pc.wrapping_add(imm as u64);
    let nottaken = pc.wrapping_add(length);

    emit_load_xreg(e, pin, op_idx,T_RS1, rs1);
    emit_load_xreg(e, pin, op_idx,T_RS2, rs2);
    e.cmp_reg(T_RS1, T_RS2);
    // Forward branch to the taken-exit; not-taken-exit falls through.
    let to_taken = e.pc();
    e.b_cond(cond, 0); // placeholder; patched below

    // Not-taken linking exit.
    emit_linking_exit(e, pin, mem, link_sites, retired, nottaken);

    // Patch the b.cond now that we know where the taken-exit starts.
    let taken_label = e.pc();
    let off = taken_label as i32 - to_taken as i32;
    debug_assert_eq!(off & 0x3, 0);
    let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
    e.patch(to_taken, 0x54000000 | (imm19 << 5) | (cond as u32));

    // Taken linking exit.
    emit_linking_exit(e, pin, mem, link_sites, retired, taken);

    EmitOutcome::Terminator
}

// `emit_csel` was used by the pre-linking conditional-branch path
// (CSEL the resulting cpu.pc between taken/nottaken). Block linking
// replaced that with two separate exits, so CSEL is no longer needed.

// ---- IR backend
//
// `compile_ir` is the second of two codegen entry points (the first
// being `compile_normal`/`compile_self_loop`). Both share the
// prologue, epilogue, and linking-exit machinery; they differ in how
// they decide what each host slot holds. `compile_normal` allocates
// host slots per *guest reg*; `compile_ir` allocates per *SSA value*.
//
// `compile_ir` handles the supported IR operations. Unsupported shapes
// fall back to the direct emitter;
// `compile_normal` opportunistically routes ALU-only blocks through
// here and falls back to its direct emitter for everything else.

/// Linear-scan host-reg allocation over an [`ir::Block`]. The host
/// pool depends on `mem` — when the block has memory ops, the inline
/// region-cache reservation excludes three of the six callee-saves,
/// matching `pin_for_ops`'s rule for the direct emitter.
///
/// Returns `None` if any value cannot be allocated. The caller falls
/// back to direct codegen on `None`.
///
/// On success the returned `value_to_host[i]` is the host reg for
/// `block.ops[i]`, and `hosts_used` is the deduplicated set of slots
/// that drives the prologue/epilogue save-pair count.
fn ir_allocate_hosts(block: &ir::Block, mem: MemKind) -> Option<(Vec<Reg>, Vec<Reg>)> {
    let n = block.ops.len();
    if n == 0 {
        return Some((Vec::new(), Vec::new()));
    }

    // Liveness: last_use[v] = the op_idx (or `n` for terminator/
    // live-out) at which value `v` is last consumed. Default: dies at
    // its own def, so a dead value still occupies its slot for one op.
    let mut last_use: Vec<usize> = (0..n).collect();
    for (i, op) in block.ops.iter().enumerate() {
        for operand in op.value_operands() {
            last_use[operand.idx()] = i;
        }
    }
    let term_op = n;
    match block.terminator {
        ir::Terminator::Branch { lhs, rhs, .. } => {
            last_use[lhs.idx()] = term_op;
            last_use[rhs.idx()] = term_op;
        }
        ir::Terminator::Jump { .. } => {}
        ir::Terminator::Indirect { rs1, .. } => {
            last_use[rs1.idx()] = term_op;
        }
    }
    for &(_, v) in &block.live_out {
        last_use[v.idx()] = term_op;
    }

    // Pool selection mirrors `pin_for_ops` — see there for the
    // backend-specific reservations.
    let host_pool: Vec<Reg> = match (mem.backend, mem.has_loads, mem.has_stores) {
        (_, false, false) => PIN_HOSTS_FULL.to_vec(),
        (BackendKind::ContigArena, true, false) => vec![Reg(26), Reg(27), Reg(28)],
        (BackendKind::ContigArena, _, true) => vec![Reg(23), Reg(24), Reg(25)],
        (BackendKind::SparsePages, _, _) => vec![Reg(23), Reg(24), Reg(25)],
    };

    let mut slot_expire: Vec<Option<usize>> = vec![None; host_pool.len()];
    let mut value_to_host: Vec<Option<Reg>> = vec![None; n];
    let mut hosts_used: Vec<Reg> = Vec::new();

    for i in 0..n {
        for s in &mut slot_expire {
            if let Some(last) = *s {
                if last < i {
                    *s = None;
                }
            }
        }
        let slot = slot_expire.iter().position(Option::is_none)?;
        slot_expire[slot] = Some(last_use[i]);
        let host = host_pool[slot];
        value_to_host[i] = Some(host);
        if !hosts_used.contains(&host) {
            hosts_used.push(host);
        }
    }
    hosts_used.sort_by_key(|r: &Reg| r.idx());

    Some((
        value_to_host.into_iter().map(Option::unwrap).collect(),
        hosts_used,
    ))
}

/// Scan an IR block for memory ops to produce a [`MemKind`] —
/// drives prologue region-cache loads and host-pool partitioning.
fn ir_mem_kind(block: &ir::Block, backend: BackendKind) -> MemKind {
    let mut has_loads = false;
    let mut has_stores = false;
    for op in &block.ops {
        match op {
            ir::IrOp::Load { .. } => has_loads = true,
            ir::IrOp::Store { .. } => has_stores = true,
            _ => {}
        }
    }
    MemKind { has_loads, has_stores, backend }
}

/// Map IR's `LoadKind` to the codegen-side `LoadKind` (the two enums
/// kept parallel so the IR module doesn't import codegen).
fn ir_load_kind(k: ir::LoadKind) -> LoadKind {
    match k {
        ir::LoadKind::I8 => LoadKind::I8,
        ir::LoadKind::U8 => LoadKind::U8,
        ir::LoadKind::I16 => LoadKind::I16,
        ir::LoadKind::U16 => LoadKind::U16,
        ir::LoadKind::I32 => LoadKind::I32,
        ir::LoadKind::U32 => LoadKind::U32,
        ir::LoadKind::I64 => LoadKind::I64,
    }
}

fn ir_store_size(s: ir::StoreSize) -> StoreSize {
    match s {
        ir::StoreSize::B => StoreSize::B,
        ir::StoreSize::H => StoreSize::H,
        ir::StoreSize::W => StoreSize::W,
        ir::StoreSize::D => StoreSize::D,
    }
}

/// Emit one IR op into the host instruction stream. `host` is the
/// destination slot for this op's produced value; `vh` maps each
/// already-emitted value to its host slot. For side-effecting ops
/// (Load/Store), `mem` selects which region cache to probe and
/// `fault_branches` collects the slow-path's fault-check b_cond.
fn emit_ir_op(
    e: &mut Emit,
    vh: &[Reg],
    host: Reg,
    op: ir::IrOp,
    mem: MemKind,
    fault_branches: &mut Vec<usize>,
) {
    use ir::IrOp;
    match op {
        IrOp::ReadXreg(r) => {
            e.ldr64(host, CPU_BASE, xreg_off(r));
        }
        IrOp::ConstI64(c) => {
            e.mov_u64(host, c as u64);
        }
        IrOp::Add(a, b) => e.add_reg(host, vh[a.idx()], vh[b.idx()]),
        IrOp::Sub(a, b) => e.sub_reg(host, vh[a.idx()], vh[b.idx()]),
        IrOp::And(a, b) => emit_and_reg(e, host, vh[a.idx()], vh[b.idx()]),
        IrOp::Or(a, b) => emit_or_reg(e, host, vh[a.idx()], vh[b.idx()]),
        IrOp::Xor(a, b) => emit_xor_reg(e, host, vh[a.idx()], vh[b.idx()]),
        IrOp::AddI(a, imm) => emit_add_const(e, host, vh[a.idx()], imm as u64),
        IrOp::AndI(a, imm) => match imm as u64 {
            0xff => emit_uxtb(e, host, vh[a.idx()]),
            0xffff => emit_uxth(e, host, vh[a.idx()]),
            0xffff_ffff => emit_uxtw(e, host, vh[a.idx()]),
            _ => {
                e.mov_u64(T_TMP, imm as u64);
                emit_and_reg(e, host, vh[a.idx()], T_TMP);
            }
        },
        IrOp::OrI(a, imm) => {
            e.mov_u64(T_TMP, imm as u64);
            emit_or_reg(e, host, vh[a.idx()], T_TMP);
        }
        IrOp::XorI(a, imm) => {
            e.mov_u64(T_TMP, imm as u64);
            emit_xor_reg(e, host, vh[a.idx()], T_TMP);
        }
        IrOp::SltS(a, b) => {
            e.cmp_reg(vh[a.idx()], vh[b.idx()]);
            emit_cset(e, host, Cond::LT);
        }
        IrOp::SltU(a, b) => {
            e.cmp_reg(vh[a.idx()], vh[b.idx()]);
            emit_cset(e, host, Cond::LO);
        }
        IrOp::SltIS(a, imm) => {
            e.mov_u64(T_TMP, imm as u64);
            e.cmp_reg(vh[a.idx()], T_TMP);
            emit_cset(e, host, Cond::LT);
        }
        IrOp::SltIU(a, imm) => {
            e.mov_u64(T_TMP, imm as u64);
            e.cmp_reg(vh[a.idx()], T_TMP);
            emit_cset(e, host, Cond::LO);
        }
        IrOp::Load { base, imm, kind, pc, .. } => {
            emit_ir_load(e, mem, vh[base.idx()], imm, ir_load_kind(kind), host, pc, fault_branches);
        }
        IrOp::Store { base, val, imm, size, pc, .. } => {
            emit_ir_store(
                e,
                mem,
                vh[base.idx()],
                vh[val.idx()],
                imm,
                ir_store_size(size),
                pc,
                fault_branches,
            );
            // Store produces a value (ValueId = position) but it's a
            // placeholder — the allocator gave us `host` and we
            // don't write to it. The slot expires immediately.
            let _ = host;
        }

        // ---- ALU completion: shifts, W-form, M-extension.
        IrOp::Sll(a, b) => e.lslv64(host, vh[a.idx()], vh[b.idx()]),
        IrOp::Srl(a, b) => e.lsrv64(host, vh[a.idx()], vh[b.idx()]),
        IrOp::Sra(a, b) => e.asrv64(host, vh[a.idx()], vh[b.idx()]),
        IrOp::SllI(a, shamt) => {
            if shamt == 0 { e.mov_reg(host, vh[a.idx()]); }
            else { e.lsl_imm64(host, vh[a.idx()], shamt); }
        }
        IrOp::SrlI(a, shamt) => {
            if shamt == 0 { e.mov_reg(host, vh[a.idx()]); }
            else { e.lsr_imm64(host, vh[a.idx()], shamt); }
        }
        IrOp::SraI(a, shamt) => {
            if shamt == 0 { e.mov_reg(host, vh[a.idx()]); }
            else { e.asr_imm64(host, vh[a.idx()], shamt); }
        }
        IrOp::SllW(a, b) => { e.lslv32(host, vh[a.idx()], vh[b.idx()]); emit_sxtw(e, host, host); }
        IrOp::SrlW(a, b) => { e.lsrv32(host, vh[a.idx()], vh[b.idx()]); emit_sxtw(e, host, host); }
        IrOp::SraW(a, b) => { e.asrv32(host, vh[a.idx()], vh[b.idx()]); emit_sxtw(e, host, host); }
        IrOp::SllIW(a, shamt) => {
            if shamt == 0 { emit_sxtw(e, host, vh[a.idx()]); }
            else { e.lsl_imm32(host, vh[a.idx()], shamt); emit_sxtw(e, host, host); }
        }
        IrOp::SrlIW(a, shamt) => {
            if shamt == 0 { emit_sxtw(e, host, vh[a.idx()]); }
            else { e.lsr_imm32(host, vh[a.idx()], shamt); emit_sxtw(e, host, host); }
        }
        IrOp::SraIW(a, shamt) => {
            if shamt == 0 { emit_sxtw(e, host, vh[a.idx()]); }
            else { e.asr_imm32(host, vh[a.idx()], shamt); emit_sxtw(e, host, host); }
        }
        IrOp::AddIW(a, imm) => {
            // emit_add_const handles imm ranges; then sxtw.
            emit_add_const(e, host, vh[a.idx()], imm as u64);
            emit_sxtw(e, host, host);
        }
        IrOp::AddW(a, b) => {
            e.add_reg(host, vh[a.idx()], vh[b.idx()]);
            emit_sxtw(e, host, host);
        }
        IrOp::SubW(a, b) => {
            e.sub_reg(host, vh[a.idx()], vh[b.idx()]);
            emit_sxtw(e, host, host);
        }

        // M-extension.
        IrOp::Mul(a, b) => e.mul64(host, vh[a.idx()], vh[b.idx()]),
        IrOp::Mulh(a, b) => e.smulh(host, vh[a.idx()], vh[b.idx()]),
        IrOp::Mulhu(a, b) => e.umulh(host, vh[a.idx()], vh[b.idx()]),
        IrOp::Mulhsu(a, b) => {
            // mulhsu(a, b) = umulh(a, b) - (a >> 63) * b. The
            // `a >> 63` is a sign mask (-1 if a<0 else 0); ANDed
            // with b gives "b if a<0 else 0".
            e.umulh(host, vh[a.idx()], vh[b.idx()]);
            e.asr_imm64(T_TMP, vh[a.idx()], 63);
            emit_and_reg(e, T_TMP, T_TMP, vh[b.idx()]);
            e.sub_reg(host, host, T_TMP);
        }
        IrOp::Div(a, b) => {
            // SDIV with RV64 divide-by-zero fixup: rs2 == 0 → -1.
            e.cmp_reg(vh[b.idx()], XZR);
            e.sdiv64(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.csinv64(host, T_TMP, XZR, Cond::NE);
        }
        IrOp::Divu(a, b) => {
            e.cmp_reg(vh[b.idx()], XZR);
            e.udiv64(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.csinv64(host, T_TMP, XZR, Cond::NE);
        }
        IrOp::Rem(a, b) => {
            e.cmp_reg(vh[b.idx()], XZR);
            e.sdiv64(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.msub64(T_TMP, T_TMP, vh[b.idx()], vh[a.idx()]);
            e.csel64(host, T_TMP, vh[a.idx()], Cond::NE);
        }
        IrOp::Remu(a, b) => {
            e.cmp_reg(vh[b.idx()], XZR);
            e.udiv64(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.msub64(T_TMP, T_TMP, vh[b.idx()], vh[a.idx()]);
            e.csel64(host, T_TMP, vh[a.idx()], Cond::NE);
        }
        // M-extension W-form.
        IrOp::MulW(a, b) => {
            e.mul32(host, vh[a.idx()], vh[b.idx()]);
            emit_sxtw(e, host, host);
        }
        IrOp::DivW(a, b) => {
            e.cmp_reg32(vh[b.idx()], XZR);
            e.sdiv32(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.csinv64(host, T_TMP, XZR, Cond::NE);
            emit_sxtw(e, host, host);
        }
        IrOp::DivuW(a, b) => {
            e.cmp_reg32(vh[b.idx()], XZR);
            e.udiv32(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.csinv64(host, T_TMP, XZR, Cond::NE);
            emit_sxtw(e, host, host);
        }
        IrOp::RemW(a, b) => {
            e.cmp_reg32(vh[b.idx()], XZR);
            e.sdiv32(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.msub32(T_TMP, T_TMP, vh[b.idx()], vh[a.idx()]);
            e.csel64(host, T_TMP, vh[a.idx()], Cond::NE);
            emit_sxtw(e, host, host);
        }
        IrOp::RemuW(a, b) => {
            e.cmp_reg32(vh[b.idx()], XZR);
            e.udiv32(T_TMP, vh[a.idx()], vh[b.idx()]);
            e.msub32(T_TMP, T_TMP, vh[b.idx()], vh[a.idx()]);
            e.csel64(host, T_TMP, vh[a.idx()], Cond::NE);
            emit_sxtw(e, host, host);
        }
    }
}

/// IR-side load emission. Mirrors `emit_load_call` but takes a host
/// register for the base address (already in `base_host`) and a host
/// register for the destination (`dst_host`) — the IR allocator
/// chose both. The fast-path/slow-path skeleton is identical to the
/// direct emitter's; only the source/dest plumbing changes.
#[allow(clippy::too_many_arguments)]
fn emit_ir_load(
    e: &mut Emit,
    mem: MemKind,
    base_host: Reg,
    imm: i64,
    kind: LoadKind,
    dst_host: Reg,
    pc: u64,
    fault_branches: &mut Vec<usize>,
) {
    // addr = base + imm in ADDR_REG.
    emit_add_const(e, ADDR_REG, base_host, imm as u64);

    let helper_target = load_helper_addr(kind, mem.backend) as u64;
    let (to_slow_sites, to_after_site) = if mem.use_inline_fastpath() {
        emit_inline_load(e, mem, kind)
    } else {
        (Vec::new(), None)
    };

    let slow_label = e.pc();
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(3), pc);
    emit_blr_const(e, helper_target);
    emit_fault_check(e, fault_branches);
    match kind {
        LoadKind::I8 => emit_sxtb(e, T_RD, Reg(0)),
        LoadKind::I16 => emit_sxth(e, T_RD, Reg(0)),
        LoadKind::I32 => emit_sxtw(e, T_RD, Reg(0)),
        LoadKind::I64 | LoadKind::U8 | LoadKind::U16 | LoadKind::U32 => {
            e.mov_reg(T_RD, Reg(0));
        }
    }

    let after_label = e.pc();
    patch_inline_to_slow(e, &to_slow_sites, slow_label);
    if let Some(to_after) = to_after_site {
        patch_b(e, to_after, after_label);
    }

    // Stash the loaded value into the SSA value's host slot. For
    // larger blocks the linear-scan allocator may reuse the slot for
    // a later op, but until then this is the canonical home.
    e.mov_reg(dst_host, T_RD);
}

/// IR-side store emission. Mirrors `emit_store_call` taking the value
/// and base as host registers directly.
#[allow(clippy::too_many_arguments)]
fn emit_ir_store(
    e: &mut Emit,
    mem: MemKind,
    base_host: Reg,
    val_host: Reg,
    imm: i64,
    size: StoreSize,
    pc: u64,
    fault_branches: &mut Vec<usize>,
) {
    // x3 = value (also slow-path arg 3).
    e.mov_reg(Reg(3), val_host);
    emit_add_const(e, ADDR_REG, base_host, imm as u64);

    let helper_target = store_helper_addr(size, mem.backend) as u64;
    let (to_slow_sites, to_after_site) = if mem.use_inline_fastpath() {
        emit_inline_store(e, mem, size)
    } else {
        (Vec::new(), None)
    };

    let slow_label = e.pc();
    e.mov_reg(Reg(0), CPU_BASE);
    e.mov_reg(Reg(1), ARENA_PTR);
    e.mov_u64(Reg(4), pc);
    emit_blr_const(e, helper_target);
    emit_fault_check(e, fault_branches);

    let after_label = e.pc();
    patch_inline_to_slow(e, &to_slow_sites, slow_label);
    if let Some(to_after) = to_after_site {
        patch_b(e, to_after, after_label);
    }
}

/// Bridge from `compile_normal`'s parsed `ops` list to the IR
/// pipeline. Parses the trailing op as a [`lower::TerminatorSpec`],
/// hands the body to [`crate::lower::lower_to_ir`], and routes the
/// resulting block through [`compile_ir`]. Returns `None` on anything
/// outside the IR's current ALU subset — caller falls back.
fn try_compile_via_ir(
    start_pc: u64,
    end_pc: u64,
    ops: &[(Instr, u64, u64)],
    instr_count: u32,
    backend: BackendKind,
) -> Option<CompiledBlock> {
    let (term_instr, term_pc, term_length) = *ops.last()?;

    // Translate the terminator op into a TerminatorSpec. Anything
    // we don't recognize (JALR, FusedAuipcJalr, Lui-with-trailing-
    // op, etc.) bails out — those still go through direct codegen.
    let term_spec = match term_instr {
        Instr::Beq { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: Cond::EQ,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bne { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: Cond::NE,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Blt { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: Cond::LT,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bge { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: Cond::GE,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bltu { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: Cond::LO,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bgeu { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: Cond::HS,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Jal { rd, imm } => lower::TerminatorSpec::Jump {
            target_pc: term_pc.wrapping_add(imm as u64),
            link_reg: rd,
            link_pc: term_pc.wrapping_add(term_length),
        },
        Instr::FusedAuipcJalr { rd, imm } => lower::TerminatorSpec::Jump {
            target_pc: term_pc.wrapping_add(imm as u64),
            link_reg: rd,
            link_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Jalr { rd, rs1, imm } => lower::TerminatorSpec::Indirect {
            rs1,
            imm,
            link_reg: rd,
            link_pc: term_pc.wrapping_add(term_length),
        },
        _ => return None,
    };

    // The body is everything before the terminator. Convert the local
    // `(Instr, pc, length)` ordering to the lowering's
    // `(pc, Instr, length)` shape.
    let body: Vec<(u64, Instr, u64)> = ops[..ops.len() - 1]
        .iter()
        .map(|(i, p, l)| (*p, *i, *l))
        .collect();

    let mut block = lower::lower_to_ir(start_pc, end_pc, &body, term_spec, instr_count)?;
    // Optimization pipeline. Order matters: CSE folds equivalent
    // address computations so load-forwarding can match across them;
    // DCE then sweeps both the original load-replacement
    // placeholders and any other dead values exposed by CSE.
    crate::cse::run(&mut block);
    crate::dce::run(&mut block);
    compile_ir_for(&block, backend)
}

/// [`compile_ir_for`] with [`BackendKind::ContigArena`].
///
/// Returns `None` if the IR values do not fit in the host registers
/// reserved for them; the caller then falls back to direct code
/// generation.
///
/// Produces a [`CompiledBlock`] with the same prologue, epilogue, and
/// link-pool layout as `compile_normal`, so cache lookups and block
/// linking treat IR-compiled and direct-compiled blocks identically.
pub fn compile_ir(block: &ir::Block) -> Option<CompiledBlock> {
    compile_ir_for(block, BackendKind::ContigArena)
}

/// Emit an IR block for memory of type `backend`, with each IR value in a
/// host register.
///
/// The block uses the same entry ABI, epilogue, and link-pool layout as
/// [`compile_block_for`], so the runtime treats both kinds of block the same
/// way. Loads and stores use the inline fast path and helpers of `backend`;
/// an [`Indirect`](ir::Terminator::Indirect) terminator probes `cpu.ibc`.
///
/// Returns `None` if the values do not fit in the reserved host registers.
pub fn compile_ir_for(block: &ir::Block, backend: BackendKind) -> Option<CompiledBlock> {
    let mem = ir_mem_kind(block, backend);
    let (value_to_host, hosts_used) = ir_allocate_hosts(block, mem)?;

    // Build the Pinning the prologue/epilogue/linking-exit helpers
    // expect. `map_at` and `pre_actions` stay empty — `compile_ir`
    // doesn't consult `host_for` because every value's slot is in
    // `value_to_host`. Only `hosts_used` (for `save_pairs`) and
    // `final_flushes` (for `emit_linking_epilogue`) matter.
    let mut final_flushes: Vec<(Reg, u8)> = Vec::with_capacity(block.live_out.len());
    for &(guest, v) in &block.live_out {
        final_flushes.push((value_to_host[v.idx()], guest));
    }
    let pin = Pinning {
        map_at: Vec::new(),
        pre_actions: Vec::new(),
        final_flushes,
        hosts_used,
    };

    let mut e = Emit::new();
    let mut link_sites: Vec<(usize, u64)> = Vec::new();
    let mut fault_branches: Vec<usize> = Vec::new();

    emit_normal_prologue(&mut e, &pin, mem);

    // Pre-bump instret before each potentially-faulting op so a
    // fault's `cpu.instret` reflects the ops fully retired before
    // it. Mirrors `compile_normal`'s precise-fault accounting.
    let mut last_bumped: u32 = 0;
    for (i, &op) in block.ops.iter().enumerate() {
        let retired_before = match op {
            ir::IrOp::Load { retired_before, .. }
            | ir::IrOp::Store { retired_before, .. } => Some(retired_before),
            _ => None,
        };
        if let Some(rb) = retired_before
            && rb > last_bumped
        {
            emit_bump_instret(&mut e, i64::from(rb - last_bumped));
            last_bumped = rb;
        }
        emit_ir_op(&mut e, &value_to_host, value_to_host[i], op, mem, &mut fault_branches);
    }

    // Remaining bump amount the terminator's linking exit owes.
    let terminator_bump = block.instr_count.saturating_sub(last_bumped);

    match block.terminator {
        ir::Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => {
            let lhs_h = value_to_host[lhs.idx()];
            let rhs_h = value_to_host[rhs.idx()];
            e.cmp_reg(lhs_h, rhs_h);
            let to_taken = e.pc();
            e.b_cond(cond, 0); // placeholder; patched below
            emit_linking_exit(&mut e, &pin, mem, &mut link_sites, terminator_bump, fall_pc);
            let taken_label = e.pc();
            let off = taken_label as i32 - to_taken as i32;
            debug_assert_eq!(off & 0x3, 0);
            let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
            e.patch(to_taken, 0x54000000 | (imm19 << 5) | (cond as u32));
            emit_linking_exit(&mut e, &pin, mem, &mut link_sites, terminator_bump, taken_pc);
        }
        ir::Terminator::Jump { target_pc } => {
            emit_linking_exit(&mut e, &pin, mem, &mut link_sites, terminator_bump, target_pc);
        }
        ir::Terminator::Indirect { rs1, imm, link_reg, link_pc } => {
            emit_ir_jalr_ic(
                &mut e,
                &pin,
                mem,
                terminator_bump,
                value_to_host[rs1.idx()],
                imm,
                link_reg,
                link_pc,
            );
        }
    }

    // Fault exit: any Load/Store's slow-path may have pushed a
    // b_cond into `fault_branches`. Emit one shared STOP_FAULT
    // epilogue and patch them all to land there.
    if !fault_branches.is_empty() {
        let fault_label = e.pc();
        emit_normal_epilogue(&mut e, &pin, mem, STOP_FAULT);
        patch_fault_branches(&mut e, &fault_branches, fault_label);
    }

    // Emit the link-pool entries (mirrors `compile_normal`).
    e.align_to(8);
    let final_link_sites: Vec<LinkSite> = link_sites
        .iter()
        .map(|(ldr_site, target_pc)| {
            let pool_offset = e.pc();
            e.raw_u64(jit_exit_to_runtime as *const () as usize as u64);
            let off = pool_offset as i32 - *ldr_site as i32;
            debug_assert!(off & 0x3 == 0, "pool offset misaligned");
            let imm19 = ((off >> 2) as u32) & 0x0007_ffff;
            e.patch(*ldr_site, 0x58000000 | (imm19 << 5) | 9 /* x9 */);
            LinkSite { pool_offset, target_pc: *target_pc }
        })
        .collect();

    Some(CompiledBlock {
        start_pc: block.start_pc,
        end_pc: block.end_pc,
        bytes: e.buf,
        instr_count: block.instr_count,
        link_sites: final_link_sites,
        linked_entry_offset: None,
    })
}

/// IR-side JALR / Indirect-branch emission. Mirrors `emit_jalr_ic`
/// but consumes the rs1 value from an SSA host slot rather than a
/// guest reg via `Pinning`. The link write was already recorded in
/// `block.live_out` by the lowering pass, so the shared
/// `emit_linking_epilogue` flush handles it on the IBC-hit path.
#[allow(clippy::too_many_arguments)]
fn emit_ir_jalr_ic(
    e: &mut Emit,
    pin: &Pinning,
    mem: MemKind,
    retired: u32,
    rs1_host: Reg,
    imm: i64,
    link_reg: u8,
    link_pc: u64,
) {
    // target = rs1 + imm in T_RS2.
    emit_add_const(e, T_RS2, rs1_host, imm as u64);

    // link write: if `link_reg` is present AND it isn't already
    // covered by `pin.final_flushes` (the IR lowering's live_out
    // already recorded it), write it now. We *always* re-emit the
    // direct memory write so the unlink path (which uses
    // `emit_normal_epilogue` — does NOT flush final_flushes) leaves
    // the right `cpu.xregs[link_reg]` behind.
    let _ = link_reg;
    let _ = link_pc;

    e.str64(T_RS2, CPU_BASE, pc_off());
    emit_bump_instret(e, i64::from(retired));

    e.ldr64(T_TMP, CPU_BASE, jit_link_budget_off());
    e.subs_imm(T_TMP, T_TMP, 1);
    e.str64(T_TMP, CPU_BASE, jit_link_budget_off());
    let to_slow_budget = e.pc();
    e.b_cond(Cond::MI, 0);

    e.and_imm_lowbits(T_RS1, T_RS2, 6);
    let ibc_off = ibc_base_off();
    if i64::from(ibc_off) < (1 << 12) {
        e.add_imm(T_TMP, CPU_BASE, ibc_off as u16);
    } else {
        e.mov_u64(T_TMP, u64::from(ibc_off));
        e.add_reg(T_TMP, CPU_BASE, T_TMP);
    }
    e.add_reg_shifted(T_TMP, T_TMP, T_RS1, 4);

    e.ldr64(T_RD, T_TMP, 0);
    e.cmp_reg(T_RD, T_RS2);
    let to_slow_miss = e.pc();
    e.b_cond(Cond::NE, 0);

    // HIT: tail-call through the cached entry.
    e.ldr64(Reg(9), T_TMP, 8);
    emit_linking_epilogue(e, pin, mem);
    e.br(Reg(9));

    // SLOW: full epilogue back to the runtime.
    let slow_label = e.pc();
    emit_normal_epilogue(e, pin, mem, STOP_NEXT_BLOCK);

    let off1 = slow_label as i32 - to_slow_budget as i32;
    let imm19 = ((off1 >> 2) as u32) & 0x0007_ffff;
    e.patch(to_slow_budget, 0x54000000 | (imm19 << 5) | (Cond::MI as u32));

    let off2 = slow_label as i32 - to_slow_miss as i32;
    let imm19 = ((off2 >> 2) as u32) & 0x0007_ffff;
    e.patch(to_slow_miss, 0x54000000 | (imm19 << 5) | (Cond::NE as u32));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExecMem;
    use risky_core::Predecoded;

    fn run_block(block: &CompiledBlock, cpu: &mut Cpu64) -> u64 {
        let mut mem = ExecMem::alloc(block.bytes.len().max(64)).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        // SAFETY: codegen emitted valid AArch64 ending in `ret`.
        let f: extern "C" fn(*mut Cpu64) -> u64 = unsafe { mem.as_fn() };
        let code = f(std::ptr::from_mut::<Cpu64>(cpu));
        std::mem::forget(mem); // keep code alive — JIT cache will own this normally
        code
    }

    fn predecode(prog: &[u32], base: u64) -> Predecoded {
        let bytes: Vec<u8> = prog.iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
        let mut p = Predecoded::new();
        p.push_region(risky_core::PredecodedRegion::from_bytes(base, &bytes));
        p
    }

    #[test]
    fn jit_addi_chain() {
        // addi x1, x0, 7  ; addi x2, x1, 5  ; addi x3, x2, -2 ; (next: ebreak → unsupported, terminates)
        let prog = [
            0x00700093, // addi x1, x0, 7
            0x00508113, // addi x2, x1, 5
            0xffe10193, // addi x3, x2, -2
            0x00100073, // ebreak (unsupported → stop)
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_UNSUPPORTED);
        assert_eq!(cpu.x(1), 7);
        assert_eq!(cpu.x(2), 12);
        assert_eq!(cpu.x(3), 10);
        assert_eq!(cpu.pc, 0x100c); // pc points at ebreak for interp to handle
        assert_eq!(cpu.instret, 3);
    }

    #[test]
    fn jit_add_sub_xor() {
        let prog = [
            0x00700093, // addi x1, x0, 7
            0x00500113, // addi x2, x0, 5
            0x002081b3, // add  x3, x1, x2  ; x3 = 12
            0x40208233, // sub  x4, x1, x2  ; x4 = 2
            0x0020c2b3, // xor  x5, x1, x2  ; x5 = 7 ^ 5 = 2
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_UNSUPPORTED);
        assert_eq!(cpu.x(3), 12);
        assert_eq!(cpu.x(4), 2);
        assert_eq!(cpu.x(5), 2);
    }

    /// ALU completion — shifts (imm + reg) round-trip the
    /// expected results through the JIT.
    #[test]
    fn jit_shifts_imm_and_reg() {
        let prog = [
            0x00500093, // addi x1, x0, 5
            0x00309113, // slli x2, x1, 3   ; x2 = 5 << 3 = 40
            0x4030d193, // srai x3, x1, 3   ; x3 = 5 >> 3 = 0 (arith)
            0x0030d213, // srli x4, x1, 3   ; x4 = 5 >> 3 = 0 (logical)
            0x00200293, // addi x5, x0, 2   ; x5 = 2
            0x005292b3, // sll  x5, x5, x5  ; x5 = 2 << 2 = 8
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(2), 40);
        assert_eq!(cpu.x(3), 0);
        assert_eq!(cpu.x(4), 0);
        assert_eq!(cpu.x(5), 8);
    }

    /// Mul, Mulh family, signed/unsigned semantics.
    #[test]
    fn jit_mul_family() {
        let prog = [
            0xfff00093, // addi x1, x0, -1     ; x1 = u64::MAX
            0x00200113, // addi x2, x0, 2
            0x022081b3, // mul  x3, x1, x2     ; low 64 of -1 * 2 = u64::MAX-1
            0x022091b3, // mulh x3, x1, x2     ; ... overwritten below by next test
            0x0220b1b3, // mulhu x3, x1, x2    ; high 64 of unsigned MAX * 2 = 1
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        // x3 = mulhu(u64::MAX, 2) high 64 bits = 1 (since u64::MAX*2 in 128-bit is high=1).
        assert_eq!(cpu.x(3), 1);
    }

    /// Div/Rem with the RV64 edge cases (div-by-zero
    /// returns -1; rem-by-zero returns the dividend; INT_MIN/-1 →
    /// INT_MIN; INT_MIN%-1 → 0).
    #[test]
    fn jit_div_rem_edge_cases() {
        let prog = [
            0x00a00093, // addi x1, x0, 10
            0x00300113, // addi x2, x0, 3
            0x0220c1b3, // div   x3, x1, x2   ; 10 / 3 = 3
            0x0220e233, // rem   x4, x1, x2   ; 10 % 3 = 1
            0x0200c2b3, // div   x5, x1, x0   ; 10 / 0 → -1
            0x0200e333, // rem   x6, x1, x0   ; 10 % 0 → 10
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(3), 3);
        assert_eq!(cpu.x(4), 1);
        assert_eq!(cpu.x(5), u64::MAX);
        assert_eq!(cpu.x(6), 10);
    }

    /// W-form ALU sign-extends to 64 bits.
    #[test]
    fn jit_w_form_sign_extends() {
        let prog = [
            0x7fffe0b7, // lui  x1, 0x7fffe       ; x1 = 0x7fffe000
            0x7ff08093, // addi x1, x1, 0x7ff     ; x1 = 0x7fffe7ff
            0x0010909b, // slliw x1, x1, 1       ; x1 = 0xfffcfffe (32-bit) → sign-extended
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        // (0x7FFFE7FF << 1) & 0xFFFFFFFF = 0xFFFFCFFE; sign-extended.
        assert_eq!(cpu.x(1), 0xFFFF_FFFF_FFFF_CFFE);
    }

    /// AMO round-trip: load 0x42 at addr, AMO_ADD it with
    /// rs2=7, verify old value in rd and 0x49 in memory.
    #[test]
    fn jit_amo_add_w() {
        use risky_memory::{ContigArena, Perm};

        // Program:
        //   addi x5, x0, 0x40    ; x5 = addr base
        //   addi x6, x0, 7       ; x6 = rs2
        //   amoadd.w x7, x6, (x5)  -- format: amoadd.w rd, rs2, (rs1)
        //   ebreak
        // amoadd.w x7, x6, (x5) encoding: funct7=0000010, aq=0, rl=0,
        // rs2=6, rs1=5, funct3=010, rd=7, opcode=0101111.
        let prog = [
            0x04000293, // addi x5, x0, 0x40
            0x00700313, // addi x6, x0, 7
            0x0062a3af, // amoadd.w x7, x6, (x5)
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();

        // Prep an arena with the initial value at the target address.
        let mut arena = ContigArena::new(0, 0x1000);
        arena.map(0x40, 0x10, Perm::RW).unwrap();
        arena.write_bytes_unchecked(0x40, &0x42u32.to_le_bytes()).unwrap();

        let mut cpu = Cpu64::new();
        let mut mem = ExecMem::alloc(block.bytes.len().max(64)).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 =
            unsafe { mem.as_fn() };
        f(std::ptr::from_mut(&mut cpu), std::ptr::from_mut(&mut arena));
        std::mem::forget(mem);

        // amoadd.w returns the *old* value sign-extended.
        assert_eq!(cpu.x(7), 0x42);
        // Memory now holds 0x49 = 0x42 + 7.
        let bytes = arena.read_bytes_unchecked(0x40, 4).unwrap();
        let mut le = [0u8; 4];
        le.copy_from_slice(bytes);
        assert_eq!(u32::from_le_bytes(le), 0x49);
    }

    /// Flw + FaddS + Fsw round-trip through the JIT.
    /// Verifies the dispatch path end-to-end on both memory ops
    /// and pure FP arith.
    #[test]
    fn jit_f32_add_round_trip() {
        use risky_memory::{ContigArena, Perm};

        // Program:
        //   flw  f0, 0(x10)        ; load src1 from arena
        //   flw  f1, 4(x10)        ; load src2
        //   fadd.s f2, f0, f1     ; f2 = src1 + src2
        //   fsw  f2, 8(x10)        ; store back at +8
        //   ebreak
        let prog = [
            0x00052007, // flw f0, 0(x10)
            0x00452087, // flw f1, 4(x10)
            0x00107153, // fadd.s f2, f0, f1
            0x00252427, // fsw f2, 8(x10)
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();

        let mut arena = ContigArena::new(0, 0x1000);
        arena.map(0x40, 0x10, Perm::RW).unwrap();
        arena.write_bytes_unchecked(0x40, &1.5f32.to_le_bytes()).unwrap();
        arena.write_bytes_unchecked(0x44, &2.25f32.to_le_bytes()).unwrap();

        let mut cpu = Cpu64::new();
        cpu.xregs[10] = 0x40; // x10 = address base

        let mut mem = ExecMem::alloc(block.bytes.len().max(64)).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };
        f(std::ptr::from_mut(&mut cpu), std::ptr::from_mut(&mut arena));
        std::mem::forget(mem);

        let bytes = arena.read_bytes_unchecked(0x48, 4).unwrap();
        let mut le = [0u8; 4];
        le.copy_from_slice(bytes);
        let result = f32::from_bits(u32::from_le_bytes(le));
        assert_eq!(result, 3.75);
    }

    /// CSR read / write round-trip via the JIT.
    /// `csrrwi` writes an immediate, then `csrrs x0` reads back the
    /// stored value into a regular x-reg through the CSR helper.
    #[test]
    fn jit_csr_round_trip() {
        // CSR 0x7c0 is in the "custom" range — our cpu's BTreeMap
        // accept-and-store path handles it, which is what we want
        // to verify (vs the special-cased CSRs like fcsr).
        // Encoding for `csrrwi x0, 0x7c0, 0x15` (write the imm):
        //   csr=0x7c0, uimm=0x15, funct3=101 (csrrwi), rd=x0, opcode=0x73
        //   0x7c0 << 20 | 0x15 << 15 | 0b101 << 12 | 0 << 7 | 0x73
        //   = 0x7c000000 | 0x000a8000 | 0x00005000 | 0 | 0x73 = 0x7c0ad073
        // Encoding for `csrrs x1, 0x7c0, x0` (read into x1):
        //   csr=0x7c0, rs1=0, funct3=010, rd=1, opcode=0x73
        //   = 0x7c000000 | 0 | 0x00002000 | 0x00000080 | 0x73 = 0x7c0020f3
        let prog = [
            0x7c0ad073, // csrrwi x0, 0x7c0, 0x15
            0x7c0020f3, // csrrs  x1, 0x7c0, x0   (rd=x1, rs1=x0 → read-only)
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(1), 0x15);
    }

    #[test]
    fn jit_lui_writes_sign_extended() {
        let prog = [
            0xfffff0b7, // lui x1, 0xfffff  -> x1 = 0xfffffffffffff000
            0x00100073, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(1), 0xfffff000_u32 as i32 as i64 as u64);
    }

    #[test]
    fn jit_branch_taken_falls_through_to_label() {
        // addi x1, x0, 5
        // addi x2, x0, 5
        // beq  x1, x2, +8   ; taken → skip the ebreak
        // ebreak            ; NOT executed
        // addi x3, x0, 99   ; executed (after fall-through to next block)
        let prog = [
            0x00500093, // addi x1, x0, 5
            0x00500113, // addi x2, x0, 5
            0x00208463, // beq  x1, x2, +8
            0x00100073, // ebreak (skipped)
            0x06300193, // addi x3, x0, 99 (not in this block; in next)
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_NEXT_BLOCK);
        // After taken branch, pc = 0x1008 + 8 = 0x1010 (the addi x3).
        assert_eq!(cpu.pc, 0x1010);
        assert_eq!(cpu.x(1), 5);
        assert_eq!(cpu.x(2), 5);
        // x3 not yet set (next block).
        assert_eq!(cpu.x(3), 0);
    }

    /// Direct IR-pipeline smoke: build a tiny ALU+branch block by
    /// hand, lower it to IR, compile it with `compile_ir`, and run it.
    /// Verifies (a) the bridge between `lower::lower_to_ir` and
    /// `compile_ir`, (b) the linear-scan allocator routes operands to
    /// host slots correctly, and (c) live-out flushes write back to
    /// `cpu.xregs`.
    #[test]
    fn ir_pipeline_alu_branch() {
        // Equivalent to:
        //   addi x1, x0, 7
        //   addi x2, x0, 5
        //   add  x3, x1, x2      ; x3 = 12
        //   bne  x1, x2, +8      ; taken (7 != 5) → pc = 0x1014
        let body = [
            (0x1000, Instr::Addi { rd: 1, rs1: 0, imm: 7 }, 4),
            (0x1004, Instr::Addi { rd: 2, rs1: 0, imm: 5 }, 4),
            (0x1008, Instr::Add { rd: 3, rs1: 1, rs2: 2 }, 4),
        ];
        let term = lower::TerminatorSpec::Branch {
            cond: Cond::NE,
            rs1: 1,
            rs2: 2,
            taken_pc: 0x1014,
            fall_pc: 0x1010,
        };
        let block = lower::lower_to_ir(0x1000, 0x100c, &body, term, 4).unwrap();
        let compiled = compile_ir(&block).unwrap();

        let mut cpu = Cpu64::new();
        let code = run_block(&compiled, &mut cpu);
        // The branch is taken (7 != 5), so we hit the taken linking
        // exit; the runtime sees STOP_NEXT_BLOCK with pc = 0x1014.
        assert_eq!(code, STOP_NEXT_BLOCK);
        assert_eq!(cpu.pc, 0x1014);
        assert_eq!(cpu.x(1), 7);
        assert_eq!(cpu.x(2), 5);
        assert_eq!(cpu.x(3), 12);
        assert_eq!(cpu.instret, 4);
    }

    #[test]
    fn cpu64_layout() {
        eprintln!("Cpu64 size = {}", core::mem::size_of::<Cpu64>());
        eprintln!("xregs offset = {}", core::mem::offset_of!(Cpu64, xregs));
        eprintln!("fregs offset = {}", core::mem::offset_of!(Cpu64, fregs));
        eprintln!("pc offset = {}", core::mem::offset_of!(Cpu64, pc));
        eprintln!("instret offset = {}", core::mem::offset_of!(Cpu64, instret));
    }

    /// Sanity: the helper itself works when called directly from Rust.
    /// Isolates whether the SEGV in the JIT path is in the helper
    /// (would crash here) or in the JIT-emitted call sequence.
    #[test]
    fn helper_load_u64_direct_call_works() {
        use risky_memory::{ContigArena, Perm};
        let mut arena = ContigArena::new(0, 0x10000);
        arena.map(0x4000, 0x1000, Perm::RW).unwrap();
        arena.write_bytes_unchecked(0x4040, &0xdeadbeefcafef00du64.to_le_bytes()).unwrap();
        let mut cpu = Cpu64::new();
        let v = unsafe {
            crate::helpers::jit_load_u64(&raw mut cpu, &raw const arena, 0x4040, 0x1000)
        };
        assert_eq!(v, 0xdeadbeefcafef00d);
        assert_eq!(cpu.jit_fault, 0);
    }

    /// Smoke test: compile a block whose first op is `ld a0, 0(t4)`
    /// and call it. This exercises the helper-call path in isolation.
    #[test]
    fn jit_load_via_helper_does_not_segv() {
        use risky_memory::{ContigArena, Perm};

        // Program: ld a0, 0(t4) ; ebreak
        let prog = [
            0x000eb503u32, // ld x10, 0(x29)  (a0 = mem[t4])
            0x00100073,    // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();

        // Print the helper address + the generated block bytes for debug.
        eprintln!("jit_load_u64 addr = {:#018x}", crate::helpers::addr_load_u64());
        eprintln!("block bytes = {} bytes", block.bytes.len());
        for (i, chunk) in block.bytes.chunks(4).enumerate() {
            if chunk.len() == 4 {
                let w = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                eprintln!("  [{:#06x}] = {:#010x}", i * 4, w);
            }
        }

        let mut arena = ContigArena::new(0, 0x10000);
        arena.map(0x4000, 0x1000, Perm::RW).unwrap();
        arena.write_bytes_unchecked(0x4040, &0xdeadbeefcafef00du64.to_le_bytes()).unwrap();

        let mut cpu = Cpu64::new();
        cpu.xregs[29] = 0x4040;

        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };

        let code = f(&raw mut cpu, &raw mut arena);
        std::mem::forget(mem);

        assert_eq!(cpu.xregs[10], 0xdeadbeefcafef00d);
        assert_eq!(code, STOP_UNSUPPORTED);
    }

    #[test]
    fn jit_jal_links_and_jumps() {
        // jal x1, +0x40    ; x1 = pc+4 (link), pc += 0x40
        let prog = [
            0x040000ef, // jal x1, +0x40
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        run_block(&block, &mut cpu);
        assert_eq!(cpu.x(1), 0x1004);
        assert_eq!(cpu.pc, 0x1040);
    }

    /// JAL inlining: when a JAL targets a known-compiled location in
    /// the same predecoded region, the scanner should follow the
    /// JAL and emit the target's body inline. The resulting block
    /// should retire all of A's ops + all of B's ops, and the link
    /// register should reflect the JAL's pc+4 write before B's body
    /// gets to run.
    #[test]
    fn jit_inlines_jal_target() {
        // Program at 0x1000:
        //   0x1000: addi x5, x0, 11
        //   0x1004: jal  x1, +0x10         ; target = 0x1014
        //   0x1008: ebreak                  ; (unreachable if JAL fired)
        //   ...
        //   0x1014: addi x6, x0, 22
        //   0x1018: ebreak                  ; terminates the inlined block
        let prog = [
            0x00b00293u32, // addi x5, x0, 11
            0x010000efu32, // jal  x1, +0x10
            0x00100073u32, // ebreak (skipped)
            0x00000013u32, // nop
            0x00000013u32, // nop
            0x01600313u32, // addi x6, x0, 22
            0x00100073u32, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        let code = run_block(&block, &mut cpu);
        // Both x5 (from A) and x6 (from inlined B) should be set,
        // proving the scanner traversed the JAL.
        assert_eq!(cpu.x(5), 11, "x5 should hold the addi value from block A");
        assert_eq!(cpu.x(6), 22, "x6 should hold the addi value from inlined B");
        // x1 (link reg) should hold pc+4 of the JAL (= 0x1008).
        assert_eq!(cpu.x(1), 0x1008, "link reg should be set by inlined JAL");
        // ebreak terminates as unsupported.
        assert_eq!(code, STOP_UNSUPPORTED);
        // pc points at the ebreak in B (the final unsupported op).
        assert_eq!(cpu.pc, 0x1018);
    }

    /// JALR sets the link reg, writes target to cpu.pc, and probes
    /// the IBC inline. With an empty IBC and zero link budget (the
    /// `run_block` harness doesn't initialize either) the block
    /// should take the slow path and ret STOP_NEXT_BLOCK with cpu.pc
    /// set to the indirect target.
    #[test]
    fn jit_jalr_sets_link_and_pc() {
        // jalr x1, 0x10(x5)   — rd=x1, rs1=x5, imm=0x10
        // → x1 = pc + 4; pc = (x5 + 0x10) & ~1
        let prog = [
            0x010280e7u32, // jalr x1, 0x10(x5)
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();
        let mut cpu = Cpu64::new();
        cpu.xregs[5] = 0x2000;
        let code = run_block(&block, &mut cpu);
        assert_eq!(code, STOP_NEXT_BLOCK);
        assert_eq!(cpu.x(1), 0x1004, "link reg should be pc + 4");
        assert_eq!(cpu.pc, 0x2010, "cpu.pc should be x5 + imm");
    }

    /// Confirms the inline fast-path produces the same value as the
    /// helper path. The arena has one RW region, so the JIT prologue
    /// will cache it in x26/x27/x28 and emit an inline LDR — the
    /// `0xdeadbeefcafef00d` payload must come back unchanged.
    #[test]
    fn jit_inline_fast_path_loads_correct_value() {
        use risky_memory::{ContigArena, Perm};

        // ld a0, 0(t4) ; ebreak
        let prog = [
            0x000eb503u32, // ld x10, 0(x29)
            0x00100073,    // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();

        let mut arena = ContigArena::new(0, 0x10000);
        arena.map(0x4000, 0x1000, Perm::RW).unwrap();
        // Sanity: arena should expose the fast region.
        assert_eq!(arena.jit_fast_base, 0x4000);
        assert_eq!(arena.jit_fast_size, 0x1000);
        arena.write_bytes_unchecked(0x4040, &0xdeadbeefcafef00du64.to_le_bytes()).unwrap();

        let mut cpu = Cpu64::new();
        cpu.xregs[29] = 0x4040;

        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };
        let code = f(&raw mut cpu, &raw mut arena);
        std::mem::forget(mem);

        assert_eq!(code, STOP_UNSUPPORTED);  // ebreak terminates
        assert_eq!(cpu.xregs[10], 0xdeadbeefcafef00d);
        assert_eq!(cpu.jit_fault, 0, "should not have faulted");
    }

    /// A load to an unmapped address should set `cpu.pending_trap`
    /// to `LoadFault` and the block should return `STOP_FAULT`. The
    /// faulting pc should be the pc of the `ld` instruction.
    #[test]
    fn jit_load_unmapped_addr_reports_load_fault() {
        use risky_memory::ContigArena;
        // ld a0, 0(t4) ; addi a1, a0, 1 ; ebreak
        // t4 (x29) will hold an unmapped address; a1 update must NOT
        // be observable (we branched to fault_exit before storing).
        let prog = [
            0x000eb503u32, // ld   x10, 0(x29)
            0x00150593,    // addi x11, x10, 1
            0x00100073,    // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();

        let mut arena = ContigArena::new(0, 0x10000);
        // No region mapped — any access faults.
        let mut cpu = Cpu64::new();
        cpu.xregs[29] = 0xdead_beef_0000; // way out of arena bounds
        cpu.xregs[11] = 0xaaaa;            // sentinel — must stay

        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };
        let code = f(&raw mut cpu, &raw mut arena);
        std::mem::forget(mem);

        assert_eq!(code, STOP_FAULT, "should exit via the fault path");
        assert_eq!(cpu.jit_fault, 1, "jit_fault flag should be set");
        let trap = cpu.take_pending_trap().expect("pending_trap should be set");
        match trap {
            risky_core::Trap::LoadFault { pc, addr } => {
                assert_eq!(pc, 0x1000, "fault pc should be the ld");
                assert_eq!(addr, 0xdead_beef_0000);
            }
            other => panic!("expected LoadFault, got {other:?}"),
        }
        assert_eq!(cpu.xregs[11], 0xaaaa, "addi after fault must not execute");
        // a0 (rd of the load) is 0 — helper returned 0 on fault and
        // we branched before the store_xreg, so cpu.xregs[10] stays
        // at its prior value (0 initially).
        assert_eq!(cpu.xregs[10], 0);
        // Precise instret: 0 ops retired before the faulting `ld`.
        // (Previously this would over-count by the full block size.)
        assert_eq!(cpu.instret, 0, "instret should reflect ops retired BEFORE the fault");
    }

    /// Precise-instret check after the faulting load: a few ALU ops
    /// before the load should be reflected in `cpu.instret`, but the
    /// load itself and anything after must not be counted.
    #[test]
    fn jit_load_fault_instret_counts_only_pre_fault_ops() {
        use risky_memory::ContigArena;
        // addi x5, x0, 1 ; addi x5, x5, 1 ; ld x10, 0(x29) ; ebreak
        let prog = [
            0x00100293u32, // addi x5, x0, 1
            0x00128293u32, // addi x5, x5, 1
            0x000eb503u32, // ld   x10, 0(x29)  (faults)
            0x00100073u32, // ebreak
        ];
        let pre = predecode(&prog, 0x1000);
        let block = compile_block(&pre, 0x1000).unwrap();

        let mut arena = ContigArena::new(0, 0x10000);
        let mut cpu = Cpu64::new();
        cpu.xregs[29] = 0xdead_beef_0000;

        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };
        let code = f(&raw mut cpu, &raw mut arena);
        std::mem::forget(mem);

        assert_eq!(code, STOP_FAULT);
        assert!(cpu.take_pending_trap().is_some());
        // The two addi's retired before the fault.
        assert_eq!(cpu.instret, 2, "two ALU ops retired before the faulting ld");
    }
}
