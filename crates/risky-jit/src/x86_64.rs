//! x86-64 code generation for guest basic blocks (x86-64 hosts only).
//!
//! [`compile_block_for`] scans a block from the predecoded table and
//! compiles it along one of two paths:
//!
//! 1. If the block ends in a branch or direct/indirect jump, it first tries
//!    the IR path: with the `cranelift` feature and the `ContigArena`
//!    backend, blocks of at least
//!    `cranelift_backend::min_instrs()` instructions go through Cranelift;
//!    otherwise the block is lowered with [`lower`],
//!    optimized with CSE and DCE, and emitted by [`compile_ir_for`], which
//!    keeps every IR value in a stack slot.
//! 2. Otherwise, or if the IR path declines, a direct emitter translates
//!    each instruction. It supports RV64I, `mul`/`mulw`, integer loads and
//!    stores (inline fast path for aligned accesses inside the
//!    `ContigArena` window, helper calls otherwise),
//!    the A extension, F/D and Zicsr through [`helpers`](crate::helpers),
//!    `wfi` (no-op), `mret`, `sret`, branches, `jal`, `jalr` (with an inline
//!    indirect-branch-cache probe), and the fused forms. A block stops before
//!    the first unsupported instruction (for example `ecall`, `fence`, or
//!    `div`) with [`STOP_UNSUPPORTED`].
//!
//! # Entry ABI
//!
//! Offset 0 of every block is a System V entry:
//! `extern "C" fn(cpu: *mut Cpu64, mem: *mut M) -> u64` with `cpu` in `rdi`
//! and `mem` in `rsi`. The block stores both in a small stack frame, keeps
//! `rdi`/`rsi` reloaded after helper calls, and restores them before a
//! linked tail-call, which tears down its own frame and jumps to the target
//! block's entry with the original arguments.
//!
//! A block may also be built with a register-resident entry, reported by
//! [`CompiledBlock::linked_entry_offset`]. Such blocks keep guest registers
//! `x2`, `x8`, `x10`, `x11`, `x14`, and `x15` in `rbx`, `rbp`, `r12`, `r13`,
//! `r14`, and `r15` across linked transfers between resident blocks. The
//! resident entry is reached only by a jump from another resident block,
//! with that block's 72-byte frame on the stack, `rdi`/`rsi` holding
//! `cpu`/`mem`, and the six guest registers live in those host registers.
//! Resident compilation is used only for blocks of at least
//! `RISKY_RESIDENT_MIN_INSTRS` instructions (environment variable read once
//! per process; unset means never).

use risky_core::decode::Instr;
use risky_core::{Cpu64, Predecoded};
use crate::{ir, lower};

/// The block (or linked chain) finished normally. `cpu.pc` is the next guest
/// PC to dispatch.
pub const STOP_NEXT_BLOCK: u64 = 0;
/// The block stopped in front of an instruction it does not compile.
/// `cpu.pc` is that instruction's PC and it has not executed; the runtime
/// should interpret it. Cranelift-compiled blocks also return this after a
/// guest access misses the inline memory window, with `cpu.pc` at the access.
pub const STOP_UNSUPPORTED: u64 = 1;
/// A helper reported a guest fault. `cpu.pc` is the faulting instruction,
/// `cpu.instret` counts only the instructions before it, and
/// `cpu.pending_trap` holds the trap.
pub const STOP_FAULT: u64 = 2;
/// Returned only by code from `trace::compile_aot_function` (`cranelift`
/// feature): the remaining fuel is smaller than the next guest block. No
/// instruction of that block has retired, and `cpu.pc` is its start.
pub const STOP_FUEL: u64 = 4;

/// A patchable linked exit in [`CompiledBlock::bytes`].
///
/// The exit loads an 8-byte target address from `pool_offset`
/// (`mov rax, [rip + disp32]`) and jumps to it after decrementing
/// `cpu.jit_link_budget`. As emitted, the pool word is the address of
/// [`jit_exit_to_runtime`] for canonical blocks and 0 for register-resident
/// blocks; a resident exit treats 0 as "return to the runtime". The runtime
/// links the exit by writing the target block's entry address there with
/// [`ExecMem::patch_u64`](crate::ExecMem::patch_u64).
#[derive(Debug, Clone, Copy)]
pub struct LinkSite {
    /// Byte offset of the 8-byte, 8-aligned pool word within the block.
    pub pool_offset: usize,
    /// Guest PC whose compiled block this exit should jump to. `cpu.pc`
    /// already holds this value when the exit is taken.
    pub target_pc: u64,
}

/// Target of an unlinked canonical exit: returns [`STOP_NEXT_BLOCK`]
/// without touching its arguments.
///
/// A source block reaches it by tail-jump with `cpu.pc` already set to the
/// exit target, so returning from it returns from the native call to the
/// runtime.
#[unsafe(no_mangle)]
pub extern "C" fn jit_exit_to_runtime(
    _cpu: *mut Cpu64,
    _arena: *mut risky_memory::ContigArena,
) -> u64 {
    STOP_NEXT_BLOCK
}

/// Guest memory type a block is compiled for. A block may only be entered
/// with a `mem` pointer of this type, and may only be linked to blocks
/// compiled for the same backend.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BackendKind {
    /// [`risky_memory::ContigArena`]. Aligned loads and stores entirely
    /// inside the arena's `jit_load_*`/`jit_fast_*` window run inline; all
    /// others call a helper.
    ContigArena,
    /// [`risky_memory::SparsePages`]. Every load and store calls a helper.
    SparsePages,
}

/// Native code for one guest block, as returned by [`compile_block_for`]
/// and the other compile functions. The bytes are position-independent and
/// can be copied into an [`ExecMem`](crate::ExecMem) unchanged.
#[derive(Debug)]
pub struct CompiledBlock {
    /// Guest PC of the first instruction.
    pub start_pc: u64,
    /// Guest PC immediately after the last instruction scanned. For trace,
    /// region, and AOT code this equals the head or function start.
    pub end_pc: u64,
    /// Host machine code, entry at offset 0, followed by the link pools.
    pub bytes: Vec<u8>,
    /// Guest instructions retired when the block runs to its end (fused
    /// pairs count as 2). Trace and region code report 0 because they update
    /// `cpu.instret` themselves.
    pub instr_count: u32,
    /// Patchable linked exits, in emission order.
    pub link_sites: Vec<LinkSite>,
    /// Offset of the register-resident entry described in the module
    /// documentation. `None` for canonical blocks, which callers and linking
    /// sources enter only at offset 0.
    pub linked_entry_offset: Option<usize>,
}

const MAX_BLOCK_INSTS: u32 = 256;
// Canonical per-block frame used by the stack-slot IR / Cranelift wrappers.
const FRAME_SIZE: i32 = 24;
const FRAME_CPU: i32 = 0;
const FRAME_MEM: i32 = 8;
// Direct-emitter blocks share this frame across native linked edges. Six
// callee-saved host registers hold the hottest statically-observed CPython
// guest registers; the original SysV values live in the frame until the
// chain returns to Rust.
const RESIDENT_FRAME_SIZE: i32 = 72;
const SAVED_RBX: i32 = 16;
const SAVED_RBP: i32 = 24;
const SAVED_R12: i32 = 32;
const SAVED_R13: i32 = 40;
const SAVED_R14: i32 = 48;
const SAVED_R15: i32 = 56;

#[inline]
fn xreg_off(i: u8) -> i32 {
    (core::mem::offset_of!(Cpu64, xregs) + (i as usize) * 8) as i32
}

#[inline]
fn pc_off() -> i32 {
    core::mem::offset_of!(Cpu64, pc) as i32
}

#[inline]
fn instret_off() -> i32 {
    core::mem::offset_of!(Cpu64, instret) as i32
}

#[inline]
fn jit_link_budget_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_link_budget) as i32
}

#[inline]
fn jit_edge_from_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_edge_from) as i32
}

#[inline]
fn jit_edge_to_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_edge_to) as i32
}

#[inline]
fn jit_edge_seq_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_edge_seq) as i32
}

#[inline]
fn ibc_base_off() -> i32 {
    core::mem::offset_of!(Cpu64, ibc) as i32
}

#[inline]
fn resident_ibc_base_off() -> i32 {
    core::mem::offset_of!(Cpu64, resident_ibc) as i32
}

#[inline]
fn jit_ibc_hits_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_ibc_hits) as i32
}

#[inline]
fn jit_ibc_misses_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_ibc_misses) as i32
}

#[inline]
fn jit_ibc_budget_exits_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_ibc_budget_exits) as i32
}

#[inline]
fn ibc_stats_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RISKY_JIT_IBC_STATS").is_some())
}

fn resident_min_instrs() -> u32 {
    static MIN: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("RISKY_RESIDENT_MIN_INSTRS")
            .ok()
            .and_then(|value| value.parse().ok())
            // Unit tests exercise the alternate ABI directly. Production
            // keeps it off until a workload benefits from mixed-boundary
            // residency; found regressions on CPython, MicroPython,
            // and QuickJS at every practical threshold.
            .unwrap_or(if cfg!(test) { 8 } else { u32::MAX })
            .max(1)
    })
}

#[inline]
fn jit_reservation_granule_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_reservation_granule) as i32
}

#[inline]
fn jit_fault_off() -> i32 {
    core::mem::offset_of!(Cpu64, jit_fault) as i32
}

#[inline]
fn arena_fast_base_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_base) as i32
}

#[inline]
fn arena_fast_size_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_size) as i32
}

#[inline]
fn arena_fast_host_ptr_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_host_ptr) as i32
}

#[inline]
fn arena_load_base_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_base) as i32
}

#[inline]
fn arena_load_size_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_size) as i32
}

#[inline]
fn arena_load_host_ptr_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_host_ptr) as i32
}

/// [`compile_block_for`] with [`BackendKind::ContigArena`].
pub fn compile_block(predecoded: &Predecoded, start_pc: u64) -> Option<CompiledBlock> {
    compile_block_for(predecoded, start_pc, BackendKind::ContigArena)
}

/// Compile the guest basic block that starts at `start_pc`.
///
/// Scanning reads instructions from `predecoded` and stops after the first
/// branch, jump, `mret`, or `sret`; in front of the first unsupported
/// instruction or PC missing from `predecoded`; or once 256 or more
/// instructions have been scanned (a fused pair counts as 2). See the module
/// documentation for the compile paths. The code is valid only for memory of
/// type `backend`.
///
/// Returns `None` if the first instruction is unsupported or not in
/// `predecoded`.
///
/// Reads the environment variables `RISKY_RESIDENT_MIN_INSTRS`,
/// `RISKY_JIT_IBC_STATS`, and (with `cranelift`) `RISKY_CLIF_MIN_INSTRS`
/// once per process.
pub fn compile_block_for(
    predecoded: &Predecoded,
    start_pc: u64,
    backend: BackendKind,
) -> Option<CompiledBlock> {
    let mut ops: Vec<(Instr, u64, u64)> = Vec::new();
    let mut retired = 0u32;
    let mut pc = start_pc;
    let end = loop {
        if retired >= MAX_BLOCK_INSTS {
            break BlockEnd::MaxReached(pc);
        }
        let Some(slot) = predecoded.slot(pc) else {
            break BlockEnd::Stop(pc);
        };
        let length = u64::from(slot.length);
        let delta = if slot.length == 8 { 2 } else { 1 };
        match classify(&slot.instr) {
            EmitClass::Straight => {
                ops.push((slot.instr, pc, length));
                retired += delta;
                pc = pc.wrapping_add(length);
            }
            EmitClass::Terminator => {
                ops.push((slot.instr, pc, length));
                retired += delta;
                pc = pc.wrapping_add(length);
                break BlockEnd::Terminator;
            }
            EmitClass::Unsupported => break BlockEnd::Stop(pc),
        }
    };

    if retired == 0 {
        return None;
    }

    if end == BlockEnd::Terminator {
        if let Some(compiled) = try_compile_via_ir(start_pc, pc, &ops, retired, backend) {
            return Some(compiled);
        }
    }

    let resident = retired >= resident_min_instrs();
    let mut e = Emit::with_resident(resident);
    if resident {
        emit_prologue(&mut e);
    } else {
        emit_canonical_prologue(&mut e);
    }
    let linked_entry_offset = resident.then(|| e.len());
    let mut link_sites = Vec::new();
    let mut cur_retired = 0u32;
    for (instr, op_pc, length) in &ops {
        let delta = if *length == 8 { 2 } else { 1 };
        cur_retired += delta;
        emit_instr(
            &mut e,
            &mut link_sites,
            *instr,
            *op_pc,
            *length,
            cur_retired,
            backend,
        );
    }

    match end {
        BlockEnd::Terminator => {}
        BlockEnd::MaxReached(at) => {
            emit_set_pc_imm(&mut e, at);
            emit_bump_instret(&mut e, retired);
            emit_return(&mut e, STOP_NEXT_BLOCK);
        }
        BlockEnd::Stop(at) => {
            emit_set_pc_imm(&mut e, at);
            emit_bump_instret(&mut e, retired);
            emit_return(&mut e, STOP_UNSUPPORTED);
        }
    }

    let final_link_sites = finish_link_sites(&mut e, link_sites, resident);
    Some(CompiledBlock {
        start_pc,
        end_pc: pc,
        bytes: e.into_bytes(),
        instr_count: retired,
        link_sites: final_link_sites,
        linked_entry_offset,
    })
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum EmitClass {
    Straight,
    Terminator,
    Unsupported,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BlockEnd {
    Terminator,
    MaxReached(u64),
    Stop(u64),
}

fn classify(instr: &Instr) -> EmitClass {
    use Instr::{Lui, Auipc, FusedLuiAddi, FusedAuipcAddi, FusedZext32, FusedSext32, Addi, Slti, Sltiu, Xori, Ori, Andi, Slli, Srli, Srai, Add, Sub, Sll, Slt, Sltu, Xor, Srl, Sra, Or, And, Addiw, Slliw, Srliw, Sraiw, Addw, Subw, Sllw, Srlw, Sraw, Mul, Mulw, Lb, Lh, Lw, Ld, Lbu, Lhu, Lwu, Sb, Sh, Sw, Sd, LrW, LrD, ScW, ScD, AmoSwapW, AmoAddW, AmoXorW, AmoAndW, AmoOrW, AmoMinW, AmoMaxW, AmoMinuW, AmoMaxuW, AmoSwapD, AmoAddD, AmoXorD, AmoAndD, AmoOrD, AmoMinD, AmoMaxD, AmoMinuD, AmoMaxuD, Flw, Fld, Fsw, Fsd, FaddS, FsubS, FmulS, FdivS, FsqrtS, FminS, FmaxS, FsgnjS, FsgnjnS, FsgnjxS, FmaddS, FmsubS, FnmaddS, FnmsubS, FcvtWS, FcvtWuS, FcvtLS, FcvtLuS, FcvtSW, FcvtSWu, FcvtSL, FcvtSLu, FmvXW, FmvWX, FeqS, FltS, FleS, FclassS, FaddD, FsubD, FmulD, FdivD, FsqrtD, FminD, FmaxD, FsgnjD, FsgnjnD, FsgnjxD, FmaddD, FmsubD, FnmaddD, FnmsubD, FcvtWD, FcvtWuD, FcvtLD, FcvtLuD, FcvtDW, FcvtDWu, FcvtDL, FcvtDLu, FcvtSD, FcvtDS, FmvXD, FmvDX, FeqD, FltD, FleD, FclassD, Csrrw, Csrrs, Csrrc, Csrrwi, Csrrsi, Csrrci, Wfi, Beq, Bne, Blt, Bge, Bltu, Bgeu, Jal, Jalr, FusedAuipcJalr, Mret, Sret};
    match instr {
        Lui { .. } | Auipc { .. } | FusedLuiAddi { .. } | FusedAuipcAddi { .. }
        | FusedZext32 { .. } | FusedSext32 { .. }
        | Addi { .. } | Slti { .. } | Sltiu { .. }
        | Xori { .. } | Ori { .. } | Andi { .. }
        | Slli { .. } | Srli { .. } | Srai { .. }
        | Add { .. } | Sub { .. } | Sll { .. } | Slt { .. } | Sltu { .. }
        | Xor { .. } | Srl { .. } | Sra { .. } | Or { .. } | And { .. }
        | Addiw { .. } | Slliw { .. } | Srliw { .. } | Sraiw { .. }
        | Addw { .. } | Subw { .. } | Sllw { .. } | Srlw { .. } | Sraw { .. }
        | Mul { .. } | Mulw { .. }
        | Lb { .. } | Lh { .. } | Lw { .. } | Ld { .. }
        | Lbu { .. } | Lhu { .. } | Lwu { .. }
        | Sb { .. } | Sh { .. } | Sw { .. } | Sd { .. }
        | LrW { .. } | LrD { .. } | ScW { .. } | ScD { .. }
        | AmoSwapW { .. } | AmoAddW { .. } | AmoXorW { .. } | AmoAndW { .. }
        | AmoOrW { .. } | AmoMinW { .. } | AmoMaxW { .. } | AmoMinuW { .. }
        | AmoMaxuW { .. } | AmoSwapD { .. } | AmoAddD { .. } | AmoXorD { .. }
        | AmoAndD { .. } | AmoOrD { .. } | AmoMinD { .. } | AmoMaxD { .. }
        | AmoMinuD { .. } | AmoMaxuD { .. }
        | Flw { .. } | Fld { .. } | Fsw { .. } | Fsd { .. }
        | FaddS { .. } | FsubS { .. } | FmulS { .. } | FdivS { .. }
        | FsqrtS { .. } | FminS { .. } | FmaxS { .. } | FsgnjS { .. }
        | FsgnjnS { .. } | FsgnjxS { .. } | FmaddS { .. } | FmsubS { .. }
        | FnmaddS { .. } | FnmsubS { .. } | FcvtWS { .. } | FcvtWuS { .. }
        | FcvtLS { .. } | FcvtLuS { .. } | FcvtSW { .. } | FcvtSWu { .. }
        | FcvtSL { .. } | FcvtSLu { .. } | FmvXW { .. } | FmvWX { .. }
        | FeqS { .. } | FltS { .. } | FleS { .. } | FclassS { .. }
        | FaddD { .. } | FsubD { .. } | FmulD { .. } | FdivD { .. }
        | FsqrtD { .. } | FminD { .. } | FmaxD { .. } | FsgnjD { .. }
        | FsgnjnD { .. } | FsgnjxD { .. } | FmaddD { .. } | FmsubD { .. }
        | FnmaddD { .. } | FnmsubD { .. } | FcvtWD { .. } | FcvtWuD { .. }
        | FcvtLD { .. } | FcvtLuD { .. } | FcvtDW { .. } | FcvtDWu { .. }
        | FcvtDL { .. } | FcvtDLu { .. } | FcvtSD { .. } | FcvtDS { .. }
        | FmvXD { .. } | FmvDX { .. } | FeqD { .. } | FltD { .. }
        | FleD { .. } | FclassD { .. }
        | Csrrw { .. } | Csrrs { .. } | Csrrc { .. }
        | Csrrwi { .. } | Csrrsi { .. } | Csrrci { .. }
        | Wfi => EmitClass::Straight,
        Beq { .. } | Bne { .. } | Blt { .. } | Bge { .. } | Bltu { .. } | Bgeu { .. }
        | Jal { .. } | Jalr { .. } | FusedAuipcJalr { .. }
        | Mret | Sret => EmitClass::Terminator,
        _ => EmitClass::Unsupported,
    }
}

fn emit_instr(
    e: &mut Emit,
    link_sites: &mut Vec<PendingLinkSite>,
    instr: Instr,
    pc: u64,
    length: u64,
    retired: u32,
    backend: BackendKind,
) {
    use Instr::{Lui, FusedLuiAddi, Auipc, FusedAuipcAddi, FusedZext32, FusedSext32, Addi, Xori, Ori, Andi, Slti, Sltiu, Slli, Srli, Srai, Add, Sub, And, Or, Xor, Mul, Sll, Srl, Sra, Slt, Sltu, Addiw, Slliw, Srliw, Sraiw, Addw, Subw, Mulw, Sllw, Srlw, Sraw, Lb, Lh, Lw, Ld, Lbu, Lhu, Lwu, Sb, Sh, Sw, Sd, LrW, LrD, ScW, ScD, AmoSwapW, AmoAddW, AmoXorW, AmoAndW, AmoOrW, AmoMinW, AmoMaxW, AmoMinuW, AmoMaxuW, AmoSwapD, AmoAddD, AmoXorD, AmoAndD, AmoOrD, AmoMinD, AmoMaxD, AmoMinuD, AmoMaxuD, Flw, Fld, Fsw, Fsd, FaddS, FsubS, FmulS, FdivS, FsqrtS, FminS, FmaxS, FsgnjS, FsgnjnS, FsgnjxS, FmaddS, FmsubS, FnmaddS, FnmsubS, FcvtWS, FcvtWuS, FcvtLS, FcvtLuS, FcvtSW, FcvtSWu, FcvtSL, FcvtSLu, FmvXW, FmvWX, FeqS, FltS, FleS, FclassS, FaddD, FsubD, FmulD, FdivD, FsqrtD, FminD, FmaxD, FsgnjD, FsgnjnD, FsgnjxD, FmaddD, FmsubD, FnmaddD, FnmsubD, FcvtWD, FcvtWuD, FcvtLD, FcvtLuD, FcvtDW, FcvtDWu, FcvtDL, FcvtDLu, FcvtSD, FcvtDS, FmvXD, FmvDX, FeqD, FltD, FleD, FclassD, Csrrw, Csrrs, Csrrc, Csrrwi, Csrrsi, Csrrci, Wfi, Beq, Bne, Blt, Bge, Bltu, Bgeu, Jal, FusedAuipcJalr, Jalr, Mret, Sret};
    match instr {
        Lui { rd, imm } | FusedLuiAddi { rd, imm } => write_xreg_imm(e, rd, imm as u64),
        Auipc { rd, imm } | FusedAuipcAddi { rd, imm } => {
            write_xreg_imm(e, rd, pc.wrapping_add(imm as u64));
        }
        FusedZext32 { rd, rs1 } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.mov_rr32(Reg64::Rax, Reg64::Rax);
            store_xreg(e, rd, Reg64::Rax);
        }
        FusedSext32 { rd, rs1 } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.cdqe();
            store_xreg(e, rd, Reg64::Rax);
        }
        Addi { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.add_ri32(Reg64::Rax, imm as i32);
            store_xreg(e, rd, Reg64::Rax);
        }
        Xori { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.xor_ri32(Reg64::Rax, imm as i32);
            store_xreg(e, rd, Reg64::Rax);
        }
        Ori { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.or_ri32(Reg64::Rax, imm as i32);
            store_xreg(e, rd, Reg64::Rax);
        }
        Andi { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.and_ri32(Reg64::Rax, imm as i32);
            store_xreg(e, rd, Reg64::Rax);
        }
        Slti { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.mov_ri64(Reg64::Rcx, imm as u64);
            emit_cmp_set(e, XCond::L);
            store_xreg(e, rd, Reg64::Rax);
        }
        Sltiu { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.mov_ri64(Reg64::Rcx, imm as u64);
            emit_cmp_set(e, XCond::B);
            store_xreg(e, rd, Reg64::Rax);
        }
        Slli { rd, rs1, shamt } => emit_shift_imm(e, rd, rs1, shamt, Shift::Shl, false),
        Srli { rd, rs1, shamt } => emit_shift_imm(e, rd, rs1, shamt, Shift::Shr, false),
        Srai { rd, rs1, shamt } => emit_shift_imm(e, rd, rs1, shamt, Shift::Sar, false),
        Add { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Add, false),
        Sub { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Sub, false),
        And { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::And, false),
        Or { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Or, false),
        Xor { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Xor, false),
        Mul { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Mul, false),
        Sll { rd, rs1, rs2 } => emit_shift_rr(e, rd, rs1, rs2, Shift::Shl, false),
        Srl { rd, rs1, rs2 } => emit_shift_rr(e, rd, rs1, rs2, Shift::Shr, false),
        Sra { rd, rs1, rs2 } => emit_shift_rr(e, rd, rs1, rs2, Shift::Sar, false),
        Slt { rd, rs1, rs2 } => emit_slt(e, rd, rs1, rs2, XCond::L),
        Sltu { rd, rs1, rs2 } => emit_slt(e, rd, rs1, rs2, XCond::B),
        Addiw { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rax, rs1);
            e.add_ri32_32(Reg64::Rax, imm as i32);
            e.cdqe();
            store_xreg(e, rd, Reg64::Rax);
        }
        Slliw { rd, rs1, shamt } => emit_shift_imm(e, rd, rs1, shamt, Shift::Shl, true),
        Srliw { rd, rs1, shamt } => emit_shift_imm(e, rd, rs1, shamt, Shift::Shr, true),
        Sraiw { rd, rs1, shamt } => emit_shift_imm(e, rd, rs1, shamt, Shift::Sar, true),
        Addw { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Add, true),
        Subw { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Sub, true),
        Mulw { rd, rs1, rs2 } => emit_alu_rr(e, rd, rs1, rs2, Alu::Mul, true),
        Sllw { rd, rs1, rs2 } => emit_shift_rr(e, rd, rs1, rs2, Shift::Shl, true),
        Srlw { rd, rs1, rs2 } => emit_shift_rr(e, rd, rs1, rs2, Shift::Shr, true),
        Sraw { rd, rs1, rs2 } => emit_shift_rr(e, rd, rs1, rs2, Shift::Sar, true),
        Lb { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::I8),
        Lh { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::I16),
        Lw { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::I32),
        Ld { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::I64),
        Lbu { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::U8),
        Lhu { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::U16),
        Lwu { rd, rs1, imm } => emit_load_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, imm, LoadKind::U32),
        Sb { rs1, rs2, imm } => emit_store_helper(e, backend, pc, retired.saturating_sub(1), rs1, rs2, imm, StoreSize::B),
        Sh { rs1, rs2, imm } => emit_store_helper(e, backend, pc, retired.saturating_sub(1), rs1, rs2, imm, StoreSize::H),
        Sw { rs1, rs2, imm } => emit_store_helper(e, backend, pc, retired.saturating_sub(1), rs1, rs2, imm, StoreSize::W),
        Sd { rs1, rs2, imm } => emit_store_helper(e, backend, pc, retired.saturating_sub(1), rs1, rs2, imm, StoreSize::D),
        LrW { rd, rs1 } => emit_lr_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, false),
        LrD { rd, rs1 } => emit_lr_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, true),
        ScW { rd, rs1, rs2 } => emit_sc_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, false),
        ScD { rd, rs1, rs2 } => emit_sc_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, true),
        AmoSwapW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_SWAP, false),
        AmoAddW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_ADD, false),
        AmoXorW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_XOR, false),
        AmoAndW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_AND, false),
        AmoOrW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_OR, false),
        AmoMinW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MIN_S, false),
        AmoMaxW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MAX_S, false),
        AmoMinuW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MIN_U, false),
        AmoMaxuW { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MAX_U, false),
        AmoSwapD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_SWAP, true),
        AmoAddD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_ADD, true),
        AmoXorD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_XOR, true),
        AmoAndD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_AND, true),
        AmoOrD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_OR, true),
        AmoMinD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MIN_S, true),
        AmoMaxD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MAX_S, true),
        AmoMinuD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MIN_U, true),
        AmoMaxuD { rd, rs1, rs2 } => emit_amo_helper(e, backend, pc, retired.saturating_sub(1), rd, rs1, rs2, crate::helpers::AMO_MAX_U, true),
        Flw { rd, rs1, imm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FLW, rd, rs1, 0, 0, imm, true),
        Fld { rd, rs1, imm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FLD, rd, rs1, 0, 0, imm, true),
        Fsw { rs1, rs2, imm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSW, 0, rs1, rs2, 0, imm, true),
        Fsd { rs1, rs2, imm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSD, 0, rs1, rs2, 0, imm, true),
        FaddS { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FADD_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FsubS { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSUB_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FmulS { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMUL_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FdivS { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FDIV_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FsqrtS { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSQRT_S | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FminS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMIN_S, rd, rs1, rs2, 0, 0, false),
        FmaxS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMAX_S, rd, rs1, rs2, 0, 0, false),
        FsgnjS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSGNJ_S, rd, rs1, rs2, 0, 0, false),
        FsgnjnS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSGNJN_S, rd, rs1, rs2, 0, 0, false),
        FsgnjxS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSGNJX_S, rd, rs1, rs2, 0, 0, false),
        FmaddS { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMADD_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FmsubS { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMSUB_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FnmaddS { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FNMADD_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FnmsubS { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FNMSUB_S | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FcvtWS { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_W_S | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtWuS { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_WU_S | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtLS { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_L_S | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtLuS { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_LU_S | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtSW { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_S_W | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtSWu { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_S_WU | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtSL { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_S_L | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtSLu { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_S_LU | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FmvXW { rd, rs1 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMV_X_W, rd, rs1, 0, 0, 0, false),
        FmvWX { rd, rs1 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMV_W_X, rd, rs1, 0, 0, 0, false),
        FeqS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FEQ_S, rd, rs1, rs2, 0, 0, false),
        FltS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FLT_S, rd, rs1, rs2, 0, 0, false),
        FleS { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FLE_S, rd, rs1, rs2, 0, 0, false),
        FclassS { rd, rs1 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCLASS_S, rd, rs1, 0, 0, 0, false),
        FaddD { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FADD_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FsubD { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSUB_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FmulD { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMUL_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FdivD { rd, rs1, rs2, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FDIV_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, 0, 0, rm == 7),
        FsqrtD { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSQRT_D | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FminD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMIN_D, rd, rs1, rs2, 0, 0, false),
        FmaxD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMAX_D, rd, rs1, rs2, 0, 0, false),
        FsgnjD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSGNJ_D, rd, rs1, rs2, 0, 0, false),
        FsgnjnD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSGNJN_D, rd, rs1, rs2, 0, 0, false),
        FsgnjxD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FSGNJX_D, rd, rs1, rs2, 0, 0, false),
        FmaddD { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMADD_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FmsubD { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMSUB_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FnmaddD { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FNMADD_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FnmsubD { rd, rs1, rs2, rs3, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FNMSUB_D | crate::helpers::fop_rm(rm), rd, rs1, rs2, rs3, 0, rm == 7),
        FcvtWD { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_W_D | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtWuD { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_WU_D | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtLD { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_L_D | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtLuD { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_LU_D | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtDW { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_D_W | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtDWu { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_D_WU | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtDL { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_D_L | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtDLu { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_D_LU | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtSD { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_S_D | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FcvtDS { rd, rs1, rm } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCVT_D_S | crate::helpers::fop_rm(rm), rd, rs1, 0, 0, 0, rm == 7),
        FmvXD { rd, rs1 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMV_X_D, rd, rs1, 0, 0, 0, false),
        FmvDX { rd, rs1 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FMV_D_X, rd, rs1, 0, 0, 0, false),
        FeqD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FEQ_D, rd, rs1, rs2, 0, 0, false),
        FltD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FLT_D, rd, rs1, rs2, 0, 0, false),
        FleD { rd, rs1, rs2 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FLE_D, rd, rs1, rs2, 0, 0, false),
        FclassD { rd, rs1 } => emit_fp_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::FOP_FCLASS_D, rd, rs1, 0, 0, 0, false),
        Csrrw { rd, rs1, csr } => emit_csr_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::COP_CSRRW, rd, rs1, csr),
        Csrrs { rd, rs1, csr } => emit_csr_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::COP_CSRRS, rd, rs1, csr),
        Csrrc { rd, rs1, csr } => emit_csr_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::COP_CSRRC, rd, rs1, csr),
        Csrrwi { rd, uimm, csr } => emit_csr_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::COP_CSRRWI, rd, uimm, csr),
        Csrrsi { rd, uimm, csr } => emit_csr_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::COP_CSRRSI, rd, uimm, csr),
        Csrrci { rd, uimm, csr } => emit_csr_helper(e, backend, pc, retired.saturating_sub(1), crate::helpers::COP_CSRRCI, rd, uimm, csr),
        Wfi => {}
        Beq { rs1, rs2, imm } => emit_branch(e, link_sites, rs1, rs2, pc, length, imm, XCond::E, retired),
        Bne { rs1, rs2, imm } => emit_branch(e, link_sites, rs1, rs2, pc, length, imm, XCond::Ne, retired),
        Blt { rs1, rs2, imm } => emit_branch(e, link_sites, rs1, rs2, pc, length, imm, XCond::L, retired),
        Bge { rs1, rs2, imm } => emit_branch(e, link_sites, rs1, rs2, pc, length, imm, XCond::Ge, retired),
        Bltu { rs1, rs2, imm } => emit_branch(e, link_sites, rs1, rs2, pc, length, imm, XCond::B, retired),
        Bgeu { rs1, rs2, imm } => emit_branch(e, link_sites, rs1, rs2, pc, length, imm, XCond::Ae, retired),
        Jal { rd, imm } => {
            write_xreg_imm(e, rd, pc.wrapping_add(length));
            emit_set_pc_imm(e, pc.wrapping_add(imm as u64));
            emit_bump_instret(e, retired);
            emit_linked_exit(e, link_sites, pc, pc.wrapping_add(imm as u64));
        }
        FusedAuipcJalr { rd, imm } => {
            let target = pc.wrapping_add(imm as u64) & !1;
            write_xreg_imm(e, rd, pc.wrapping_add(length));
            emit_set_pc_imm(e, target);
            emit_bump_instret(e, retired);
            emit_linked_exit(e, link_sites, pc, target);
        }
        Jalr { rd, rs1, imm } => {
            emit_jalr_ic(e, pc, length, rd, rs1, imm, retired);
        }
        Mret => emit_xret_helper(e, retired, true),
        Sret => emit_xret_helper(e, retired, false),
        _ => unreachable!("classifier accepted unsupported op"),
    }
}

#[derive(Copy, Clone)]
enum Alu {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Mul,
}

#[derive(Copy, Clone)]
enum Shift {
    Shl,
    Shr,
    Sar,
}

fn emit_alu_rr(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, op: Alu, word: bool) {
    load_xreg(e, Reg64::Rax, rs1);
    load_xreg(e, Reg64::Rcx, rs2);
    if word {
        match op {
            Alu::Add => e.add_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Sub => e.sub_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Mul => e.imul_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::And => e.and_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Or => e.or_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Xor => e.xor_rr32(Reg64::Rax, Reg64::Rcx),
        }
        e.cdqe();
    } else {
        match op {
            Alu::Add => e.add_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Sub => e.sub_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Mul => e.imul_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::And => e.and_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Or => e.or_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Xor => e.xor_rr64(Reg64::Rax, Reg64::Rcx),
        }
    }
    store_xreg(e, rd, Reg64::Rax);
}

fn emit_shift_imm(e: &mut Emit, rd: u8, rs1: u8, shamt: u8, op: Shift, word: bool) {
    load_xreg(e, Reg64::Rax, rs1);
    if word {
        e.shift_ri32(Reg64::Rax, op, shamt);
        e.cdqe();
    } else {
        e.shift_ri64(Reg64::Rax, op, shamt);
    }
    store_xreg(e, rd, Reg64::Rax);
}

fn emit_shift_rr(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, op: Shift, word: bool) {
    load_xreg(e, Reg64::Rax, rs1);
    load_xreg(e, Reg64::Rcx, rs2);
    if word {
        e.shift_rcl32(Reg64::Rax, op);
        e.cdqe();
    } else {
        e.shift_rcl64(Reg64::Rax, op);
    }
    store_xreg(e, rd, Reg64::Rax);
}

fn emit_slt(e: &mut Emit, rd: u8, rs1: u8, rs2: u8, cond: XCond) {
    load_xreg(e, Reg64::Rax, rs1);
    load_xreg(e, Reg64::Rcx, rs2);
    emit_cmp_set(e, cond);
    store_xreg(e, rd, Reg64::Rax);
}

fn emit_cmp_set(e: &mut Emit, cond: XCond) {
    e.cmp_rr64(Reg64::Rax, Reg64::Rcx);
    e.setcc_al(cond);
    e.movzx_rax_al();
}

#[derive(Copy, Clone)]
enum LoadKind {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
}

impl LoadKind {
    const fn width_bytes(self) -> u8 {
        match self {
            LoadKind::I8 | LoadKind::U8 => 1,
            LoadKind::I16 | LoadKind::U16 => 2,
            LoadKind::I32 | LoadKind::U32 => 4,
            LoadKind::I64 => 8,
        }
    }
}

#[derive(Copy, Clone)]
enum StoreSize {
    B,
    H,
    W,
    D,
}

impl StoreSize {
    const fn width_bytes(self) -> u8 {
        match self {
            StoreSize::B => 1,
            StoreSize::H => 2,
            StoreSize::W => 4,
            StoreSize::D => 8,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_load_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    rd: u8,
    rs1: u8,
    imm: i64,
    kind: LoadKind,
) {
    load_xreg(e, Reg64::Rdx, rs1);
    e.add_ri32(Reg64::Rdx, imm as i32);
    if backend == BackendKind::ContigArena {
        let slow_sites = emit_contig_load_fast(e, kind);
        let done = e.jmp_rel32();
        let slow_label = e.len();
        patch_all(e, &slow_sites, slow_label);
        emit_load_slow_helper(e, backend, pc, retired_before, kind);
        let done_label = e.len();
        e.patch_rel32(done, done_label);
    } else {
        emit_load_slow_helper(e, backend, pc, retired_before, kind);
    }
    store_xreg(e, rd, Reg64::Rax);
}

#[allow(clippy::too_many_arguments)]
fn emit_store_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    rs1: u8,
    rs2: u8,
    imm: i64,
    size: StoreSize,
) {
    load_xreg(e, Reg64::Rdx, rs1);
    e.add_ri32(Reg64::Rdx, imm as i32);
    load_xreg(e, Reg64::Rcx, rs2);
    if backend == BackendKind::ContigArena {
        let slow_sites = emit_contig_store_fast(e, size);
        let done = e.jmp_rel32();
        let slow_label = e.len();
        patch_all(e, &slow_sites, slow_label);
        emit_store_slow_helper(e, backend, pc, retired_before, size);
        let done_label = e.len();
        e.patch_rel32(done, done_label);
    } else {
        emit_store_slow_helper(e, backend, pc, retired_before, size);
    }
}

fn emit_load_slow_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    kind: LoadKind,
) {
    restore_args(e);
    e.mov_ri64(Reg64::Rcx, pc);
    emit_call_abs(e, load_helper_addr(kind, backend));
    restore_args(e);
    emit_fault_check(e, pc, retired_before);
    match kind {
        LoadKind::I8 => e.movsx_rax_al(),
        LoadKind::I16 => e.movsx_rax_ax(),
        LoadKind::I32 => e.cdqe(),
        LoadKind::I64 | LoadKind::U8 | LoadKind::U16 | LoadKind::U32 => {}
    }
}

fn emit_store_slow_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    size: StoreSize,
) {
    restore_args(e);
    e.mov_ri64(Reg64::R8, pc);
    emit_call_abs(e, store_helper_addr(size, backend));
    restore_args(e);
    emit_fault_check(e, pc, retired_before);
}

fn emit_contig_load_fast(e: &mut Emit, kind: LoadKind) -> Vec<usize> {
    let mut slow = Vec::new();
    emit_contig_bounds_check(
        e,
        arena_load_base_off(),
        arena_load_size_off(),
        kind.width_bytes(),
        &mut slow,
    );
    e.mov_rm64(Reg64::R10, Reg64::Rsi, arena_load_host_ptr_off());
    e.add_rr64(Reg64::R10, Reg64::R11);
    match kind {
        LoadKind::I8 => e.movsx_rax_m8(Reg64::R10, 0),
        LoadKind::I16 => e.movsx_rax_m16(Reg64::R10, 0),
        LoadKind::I32 => e.movsxd_rax_m32(Reg64::R10, 0),
        LoadKind::I64 => e.mov_rm64(Reg64::Rax, Reg64::R10, 0),
        LoadKind::U8 => e.movzx_rax_m8(Reg64::R10, 0),
        LoadKind::U16 => e.movzx_rax_m16(Reg64::R10, 0),
        LoadKind::U32 => e.mov_rax_m32(Reg64::R10, 0),
    }
    slow
}

fn emit_contig_store_fast(e: &mut Emit, size: StoreSize) -> Vec<usize> {
    let mut slow = Vec::new();
    // A store to the 8-byte granule of an LR reservation takes the helper,
    // which clears an overlapping reservation as the interpreter does.
    e.mov_rr64(Reg64::Rax, Reg64::Rdx);
    e.and_ri32(Reg64::Rax, -8);
    e.mov_rm64(Reg64::R10, Reg64::Rdi, jit_reservation_granule_off());
    e.cmp_rr64(Reg64::Rax, Reg64::R10);
    slow.push(e.jcc_rel32(XCond::E));
    emit_contig_bounds_check(
        e,
        arena_fast_base_off(),
        arena_fast_size_off(),
        size.width_bytes(),
        &mut slow,
    );
    e.mov_rm64(Reg64::R10, Reg64::Rsi, arena_fast_host_ptr_off());
    e.add_rr64(Reg64::R10, Reg64::R11);
    match size {
        StoreSize::B => e.mov_mr8(Reg64::R10, 0, Reg64::Rcx),
        StoreSize::H => e.mov_mr16(Reg64::R10, 0, Reg64::Rcx),
        StoreSize::W => e.mov_mr32(Reg64::R10, 0, Reg64::Rcx),
        StoreSize::D => e.mov_mr64(Reg64::R10, 0, Reg64::Rcx),
    }
    slow
}

fn emit_contig_bounds_check(
    e: &mut Emit,
    base_off: i32,
    size_off: i32,
    width: u8,
    slow: &mut Vec<usize>,
) {
    // A misaligned guest address takes the helper, which reports the same
    // MisalignedLoad/MisalignedStore trap as the interpreter.
    if width > 1 {
        e.mov_rr64(Reg64::Rax, Reg64::Rdx);
        e.and_ri32(Reg64::Rax, i32::from(width - 1));
        slow.push(e.jcc_rel32(XCond::Ne));
    }
    e.mov_rm64(Reg64::R10, Reg64::Rsi, base_off);
    e.mov_rr64(Reg64::R11, Reg64::Rdx);
    e.sub_rr64(Reg64::R11, Reg64::R10);
    e.mov_rm64(Reg64::R10, Reg64::Rsi, size_off);
    e.cmp_rr64(Reg64::R11, Reg64::R10);
    slow.push(e.jcc_rel32(XCond::Ae));
    if width > 1 {
        e.mov_rr64(Reg64::Rax, Reg64::R11);
        e.add_ri32(Reg64::Rax, i32::from(width - 1));
        e.cmp_rr64(Reg64::Rax, Reg64::R10);
        slow.push(e.jcc_rel32(XCond::Ae));
    }
}

fn patch_all(e: &mut Emit, sites: &[usize], label: usize) {
    for &site in sites {
        e.patch_rel32(site, label);
    }
}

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

fn emit_lr_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    rd: u8,
    rs1: u8,
    width_d: bool,
) {
    load_xreg(e, Reg64::Rdx, rs1);
    restore_args(e);
    e.mov_ri64(Reg64::Rcx, pc);
    let target = match (backend, width_d) {
        (BackendKind::ContigArena, false) => crate::helpers::addr_lr_w(),
        (BackendKind::ContigArena, true) => crate::helpers::addr_lr_d(),
        (BackendKind::SparsePages, false) => crate::helpers::addr_lr_w_sparse(),
        (BackendKind::SparsePages, true) => crate::helpers::addr_lr_d_sparse(),
    };
    emit_call_abs(e, target);
    restore_args(e);
    emit_fault_check(e, pc, retired_before);
    store_xreg(e, rd, Reg64::Rax);
}

#[allow(clippy::too_many_arguments)]
fn emit_sc_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    rd: u8,
    rs1: u8,
    rs2: u8,
    width_d: bool,
) {
    load_xreg(e, Reg64::Rdx, rs1);
    load_xreg(e, Reg64::Rcx, rs2);
    restore_args(e);
    e.mov_ri64(Reg64::R8, pc);
    let target = match (backend, width_d) {
        (BackendKind::ContigArena, false) => crate::helpers::addr_sc_w(),
        (BackendKind::ContigArena, true) => crate::helpers::addr_sc_d(),
        (BackendKind::SparsePages, false) => crate::helpers::addr_sc_w_sparse(),
        (BackendKind::SparsePages, true) => crate::helpers::addr_sc_d_sparse(),
    };
    emit_call_abs(e, target);
    restore_args(e);
    emit_fault_check(e, pc, retired_before);
    store_xreg(e, rd, Reg64::Rax);
}

#[allow(clippy::too_many_arguments)]
fn emit_amo_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    rd: u8,
    rs1: u8,
    rs2: u8,
    op_id: u64,
    width_d: bool,
) {
    load_xreg(e, Reg64::Rdx, rs1);
    load_xreg(e, Reg64::Rcx, rs2);
    restore_args(e);
    e.mov_ri64(Reg64::R8, op_id);
    e.mov_ri64(Reg64::R9, pc);
    let target = match (backend, width_d) {
        (BackendKind::ContigArena, false) => crate::helpers::addr_amo_w(),
        (BackendKind::ContigArena, true) => crate::helpers::addr_amo_d(),
        (BackendKind::SparsePages, false) => crate::helpers::addr_amo_w_sparse(),
        (BackendKind::SparsePages, true) => crate::helpers::addr_amo_d_sparse(),
    };
    emit_call_abs(e, target);
    restore_args(e);
    emit_fault_check(e, pc, retired_before);
    store_xreg(e, rd, Reg64::Rax);
}

#[allow(clippy::too_many_arguments)]
fn emit_fp_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    op_id: u32,
    rd: u8,
    rs1: u8,
    rs2: u8,
    rs3: u8,
    imm: i64,
    needs_fault_check: bool,
) {
    let regs = crate::helpers::pack_regs(rd, rs1, rs2, rs3);
    restore_args(e);
    e.mov_ri64(Reg64::Rdx, u64::from(op_id));
    e.mov_ri64(Reg64::Rcx, u64::from(regs));
    e.mov_ri64(Reg64::R8, imm as u64);
    e.mov_ri64(Reg64::R9, pc);
    let target = match backend {
        BackendKind::ContigArena => crate::helpers::addr_fp_step(),
        BackendKind::SparsePages => crate::helpers::addr_fp_step_sparse(),
    };
    emit_call_abs(e, target);
    restore_args(e);
    if needs_fault_check {
        emit_fault_check(e, pc, retired_before);
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_csr_helper(
    e: &mut Emit,
    backend: BackendKind,
    pc: u64,
    retired_before: u32,
    op_id: u32,
    rd: u8,
    rs1_or_uimm: u8,
    csr: u16,
) {
    let regs = crate::helpers::pack_regs(rd, rs1_or_uimm, 0, 0);
    restore_args(e);
    // Blocks add their retired count at exits. Make cpu.instret exact for
    // the duration of the call so `cycle`/`instret` reads match the
    // interpreter, then take the temporary amount back out.
    emit_bump_instret(e, retired_before);
    e.mov_ri64(Reg64::Rdx, u64::from(op_id));
    e.mov_ri64(Reg64::Rcx, u64::from(regs));
    e.mov_ri64(Reg64::R8, u64::from(csr));
    e.mov_ri64(Reg64::R9, pc);
    let target = match backend {
        BackendKind::ContigArena => crate::helpers::addr_csr_step(),
        BackendKind::SparsePages => crate::helpers::addr_csr_step_sparse(),
    };
    emit_call_abs(e, target);
    restore_args(e);
    if retired_before != 0 {
        e.add_m64_imm32(Reg64::Rdi, instret_off(), -(retired_before as i32));
    }
}

fn emit_xret_helper(e: &mut Emit, retired: u32, is_mret: bool) {
    restore_cpu_arg(e);
    let target = if is_mret {
        crate::helpers::addr_mret()
    } else {
        crate::helpers::addr_sret()
    };
    emit_call_abs(e, target);
    restore_args(e);
    emit_bump_instret(e, retired);
    emit_return(e, STOP_NEXT_BLOCK);
}

#[allow(clippy::too_many_arguments)]
fn emit_branch(
    e: &mut Emit,
    link_sites: &mut Vec<PendingLinkSite>,
    rs1: u8,
    rs2: u8,
    pc: u64,
    length: u64,
    imm: i64,
    cond: XCond,
    retired: u32,
) {
    emit_bump_instret(e, retired);
    load_xreg(e, Reg64::Rax, rs1);
    load_xreg(e, Reg64::Rcx, rs2);
    e.cmp_rr64(Reg64::Rax, Reg64::Rcx);
    let taken_jcc = e.jcc_rel32(cond);
    emit_set_pc_imm(e, pc.wrapping_add(length));
    emit_linked_exit(e, link_sites, pc, pc.wrapping_add(length));
    let taken_label = e.len();
    e.patch_rel32(taken_jcc, taken_label);
    let target = pc.wrapping_add(imm as u64);
    emit_set_pc_imm(e, target);
    emit_linked_exit(e, link_sites, pc, target);
}

fn emit_set_pc_imm(e: &mut Emit, pc: u64) {
    e.mov_ri64(Reg64::Rax, pc);
    e.mov_mr64(Reg64::Rdi, pc_off(), Reg64::Rax);
}

fn emit_prologue(e: &mut Emit) {
    e.sub_rsp_imm8(RESIDENT_FRAME_SIZE as u8);
    e.mov_mr64(Reg64::Rsp, FRAME_CPU, Reg64::Rdi);
    e.mov_mr64(Reg64::Rsp, FRAME_MEM, Reg64::Rsi);
    e.mov_mr64(Reg64::Rsp, SAVED_RBX, Reg64::Rbx);
    e.mov_mr64(Reg64::Rsp, SAVED_RBP, Reg64::Rbp);
    e.mov_mr64(Reg64::Rsp, SAVED_R12, Reg64::R12);
    e.mov_mr64(Reg64::Rsp, SAVED_R13, Reg64::R13);
    e.mov_mr64(Reg64::Rsp, SAVED_R14, Reg64::R14);
    e.mov_mr64(Reg64::Rsp, SAVED_R15, Reg64::R15);
    reload_resident(e);
}

fn emit_epilogue(e: &mut Emit) {
    spill_resident(e);
    e.mov_rm64(Reg64::Rbx, Reg64::Rsp, SAVED_RBX);
    e.mov_rm64(Reg64::Rbp, Reg64::Rsp, SAVED_RBP);
    e.mov_rm64(Reg64::R12, Reg64::Rsp, SAVED_R12);
    e.mov_rm64(Reg64::R13, Reg64::Rsp, SAVED_R13);
    e.mov_rm64(Reg64::R14, Reg64::Rsp, SAVED_R14);
    e.mov_rm64(Reg64::R15, Reg64::Rsp, SAVED_R15);
    e.add_rsp_imm8(RESIDENT_FRAME_SIZE as u8);
}

fn emit_canonical_prologue(e: &mut Emit) {
    e.sub_rsp_imm8(FRAME_SIZE as u8);
    e.mov_mr64(Reg64::Rsp, FRAME_CPU, Reg64::Rdi);
    e.mov_mr64(Reg64::Rsp, FRAME_MEM, Reg64::Rsi);
}

fn emit_canonical_epilogue(e: &mut Emit) {
    e.add_rsp_imm8(FRAME_SIZE as u8);
}

fn restore_cpu_arg(e: &mut Emit) {
    e.mov_rm64(Reg64::Rdi, Reg64::Rsp, FRAME_CPU);
}

fn restore_args(e: &mut Emit) {
    restore_cpu_arg(e);
    e.mov_rm64(Reg64::Rsi, Reg64::Rsp, FRAME_MEM);
}

fn emit_call_abs(e: &mut Emit, target: usize) {
    // Helpers observe and may update canonical Cpu64 state. Resident guest
    // registers therefore cross helper calls through Cpu64, while the host's
    // callee-saved convention protects the physical registers themselves.
    if e.resident {
        spill_resident(e);
    }
    e.mov_ri64(Reg64::Rax, target as u64);
    e.call_rax();
    if e.resident {
        restore_args(e);
        reload_resident(e);
    }
}

fn emit_fault_check(e: &mut Emit, pc: u64, retired_before: u32) {
    e.mov_rm64(Reg64::R10, Reg64::Rdi, jit_fault_off());
    e.test_rr64(Reg64::R10, Reg64::R10);
    let no_fault = e.jcc_rel32(XCond::E);
    emit_set_pc_imm(e, pc);
    emit_bump_instret(e, retired_before);
    emit_return(e, STOP_FAULT);
    let after = e.len();
    e.patch_rel32(no_fault, after);
}

fn emit_bump_instret(e: &mut Emit, amount: u32) {
    if amount != 0 {
        e.add_m64_imm32(Reg64::Rdi, instret_off(), amount as i32);
    }
}

fn emit_return(e: &mut Emit, code: u64) {
    e.mov_ri64(Reg64::Rax, code);
    if e.resident {
        emit_epilogue(e);
    } else {
        emit_canonical_epilogue(e);
    }
    e.ret();
}

fn emit_canonical_return(e: &mut Emit, code: u64) {
    e.mov_ri64(Reg64::Rax, code);
    emit_canonical_epilogue(e);
    e.ret();
}

fn emit_linked_exit(
    e: &mut Emit,
    link_sites: &mut Vec<PendingLinkSite>,
    source_pc: u64,
    target_pc: u64,
) {
    if !e.resident {
        emit_canonical_linked_exit(e, link_sites, source_pc, target_pc);
        return;
    }
    e.mov_rm64(Reg64::Rax, Reg64::Rdi, jit_link_budget_off());
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_before = e.jcc_rel32(XCond::E);
    e.sub_ri32(Reg64::Rax, 1);
    e.mov_mr64(Reg64::Rdi, jit_link_budget_off(), Reg64::Rax);
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_after = e.jcc_rel32(XCond::E);
    let disp_off = e.mov_rax_rip_disp32(0);
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let unresolved = e.jcc_rel32(XCond::E);
    e.jmp_rax();
    let runtime_exit = e.len();
    e.patch_rel32(zero_before, runtime_exit);
    e.patch_rel32(zero_after, runtime_exit);
    e.patch_rel32(unresolved, runtime_exit);
    emit_edge_sample_imm(e, source_pc, target_pc);
    emit_return(e, STOP_NEXT_BLOCK);
    link_sites.push(PendingLinkSite { disp_off, target_pc });
}

fn emit_canonical_linked_exit(
    e: &mut Emit,
    link_sites: &mut Vec<PendingLinkSite>,
    source_pc: u64,
    target_pc: u64,
) {
    e.mov_rm64(Reg64::Rax, Reg64::Rdi, jit_link_budget_off());
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_before = e.jcc_rel32(XCond::E);
    e.sub_ri32(Reg64::Rax, 1);
    e.mov_mr64(Reg64::Rdi, jit_link_budget_off(), Reg64::Rax);
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_after = e.jcc_rel32(XCond::E);
    let disp_off = e.mov_rax_rip_disp32(0);
    restore_args(e);
    emit_canonical_epilogue(e);
    e.jmp_rax();
    let runtime_exit = e.len();
    e.patch_rel32(zero_before, runtime_exit);
    e.patch_rel32(zero_after, runtime_exit);
    emit_edge_sample_imm(e, source_pc, target_pc);
    emit_canonical_return(e, STOP_NEXT_BLOCK);
    link_sites.push(PendingLinkSite { disp_off, target_pc });
}

/// Emit an inline indirect-branch-cache probe for x86_64 JALR.
///
/// On a tag hit this tail-calls the already-compiled target block without
/// returning through Rust's dispatcher. A miss exits normally; the runtime
/// compiles/looks up the target and fills the same cache row. The linked-block
/// budget remains the safepoint mechanism for limits and cancellation.
fn emit_jalr_ic(
    e: &mut Emit,
    pc: u64,
    length: u64,
    rd: u8,
    rs1: u8,
    imm: i64,
    retired: u32,
) {
    debug_assert_eq!(risky_core::cpu::IBC_SIZE, 64);
    let stats = ibc_stats_enabled();

    // RDX is kept live as the exact guest target throughout the probe.
    load_xreg(e, Reg64::Rdx, rs1);
    e.add_ri32(Reg64::Rdx, imm as i32);
    e.and_ri32(Reg64::Rdx, -2);
    write_xreg_imm(e, rd, pc.wrapping_add(length));
    e.mov_mr64(Reg64::Rdi, pc_off(), Reg64::Rdx);
    emit_bump_instret(e, retired);
    // Preserve the existing x86 linking-budget semantics: no tail-call when
    // entering with zero, and the decrement that reaches zero is a safepoint.
    e.mov_rm64(Reg64::Rax, Reg64::Rdi, jit_link_budget_off());
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_before = e.jcc_rel32(XCond::E);
    e.sub_ri32(Reg64::Rax, 1);
    e.mov_mr64(Reg64::Rdi, jit_link_budget_off(), Reg64::Rax);
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_after = e.jcc_rel32(XCond::E);

    // RV64GC PCs are two-byte aligned. Hashing the raw address wastes bit
    // zero and leaves half of a 64-row table unreachable.
    e.mov_rr64(Reg64::Rcx, Reg64::Rdx);
    e.shift_ri64(Reg64::Rcx, Shift::Shr, 1);
    e.and_ri32(Reg64::Rcx, (risky_core::cpu::IBC_SIZE - 1) as i32);
    e.shift_ri64(Reg64::Rcx, Shift::Shl, 4); // sizeof(IbcEntry) = 16
    e.add_rr64(Reg64::Rcx, Reg64::Rdi);

    let ibc_off = if e.resident {
        resident_ibc_base_off()
    } else {
        ibc_base_off()
    };
    e.mov_rm64(Reg64::Rax, Reg64::Rcx, ibc_off);
    e.cmp_rr64(Reg64::Rax, Reg64::Rdx);
    let miss = e.jcc_rel32(XCond::Ne);

    if stats {
        e.add_m64_imm32(Reg64::Rdi, jit_ibc_hits_off(), 1);
    }
    e.mov_rm64(Reg64::Rax, Reg64::Rcx, ibc_off + 8);
    if !e.resident {
        // Canonical cache entries use normal SysV block entries. Tear down
        // this source block's canonical frame before the tail-call.
        restore_args(e);
        emit_canonical_epilogue(e);
    }
    // Resident entries keep the shared frame and host-register file alive.
    e.jmp_rax();

    let miss_label = e.len();
    e.patch_rel32(miss, miss_label);
    if stats {
        e.add_m64_imm32(Reg64::Rdi, jit_ibc_misses_off(), 1);
    }
    emit_return(e, STOP_NEXT_BLOCK);

    let budget_label = e.len();
    e.patch_rel32(zero_before, budget_label);
    e.patch_rel32(zero_after, budget_label);
    if stats {
        e.add_m64_imm32(Reg64::Rdi, jit_ibc_budget_exits_off(), 1);
    }
    emit_edge_sample_reg(e, pc, Reg64::Rdx);
    emit_return(e, STOP_NEXT_BLOCK);
}

/// Publish one sampled edge. This is deliberately emitted only on paths that
/// already return to Rust: a linked-chain budget safepoint or IBC miss.
fn emit_edge_sample_imm(e: &mut Emit, source_pc: u64, target_pc: u64) {
    e.mov_ri64(Reg64::Rax, source_pc);
    e.mov_mr64(Reg64::Rdi, jit_edge_from_off(), Reg64::Rax);
    e.mov_ri64(Reg64::Rax, target_pc);
    e.mov_mr64(Reg64::Rdi, jit_edge_to_off(), Reg64::Rax);
    e.add_m64_imm32(Reg64::Rdi, jit_edge_seq_off(), 1);
}

fn emit_edge_sample_reg(e: &mut Emit, source_pc: u64, target: Reg64) {
    e.mov_ri64(Reg64::Rax, source_pc);
    e.mov_mr64(Reg64::Rdi, jit_edge_from_off(), Reg64::Rax);
    e.mov_mr64(Reg64::Rdi, jit_edge_to_off(), target);
    e.add_m64_imm32(Reg64::Rdi, jit_edge_seq_off(), 1);
}

fn finish_link_sites(
    e: &mut Emit,
    pending: Vec<PendingLinkSite>,
    resident_source: bool,
) -> Vec<LinkSite> {
    e.align_to(8);
    pending
        .into_iter()
        .map(|site| {
            let pool_offset = e.len();
            e.raw_u64(if resident_source {
                0
            } else {
                jit_exit_to_runtime as *const () as usize as u64
            });
            let next_rip = site.disp_off + 4;
            let disp = pool_offset as i64 - next_rip as i64;
            e.patch_i32(site.disp_off, disp as i32);
            LinkSite {
                pool_offset,
                target_pc: site.target_pc,
            }
        })
        .collect()
}

/// wrap a self-contained Cranelift-compiled block body in the
/// standard linked-exit shell, so Cranelift blocks participate in
/// block-linking exactly like native ones.
///
/// The body is `extern "C" fn(*mut Cpu64, *mut M) -> u64` returning the
/// exit index (0 = jump target / branch fall-through, 1 = branch taken).
/// It has already flushed live-out registers, bumped `instret`, and
/// stored the next pc — the wrapper only routes the exit through the
/// budget-checked, pool-patched linked jump. Layout: [wrapper + pool]
/// [aligned body], with a position-independent `call rel32` between them,
/// so the whole block installs into ExecMem like any other.
#[cfg(feature = "cranelift")]
pub(crate) fn wrap_linked_body(
    start_pc: u64,
    end_pc: u64,
    instr_count: u32,
    body: &[u8],
    exits: &[u64],
    bail: bool,
) -> CompiledBlock {
    let mut e = Emit::new();
    let mut pending = Vec::new();
    emit_canonical_prologue(&mut e);
    let call_imm = e.call_rel32();
    // The body clobbers caller-saved rdi/rsi; the linked exits need them.
    restore_args(&mut e);
    // Body returned 2 → a memory fast-window miss. The body already flushed
    // precise state (dirty regs, pc, partial instret), so hand control back
    // to the interpreter for one step (STOP_UNSUPPORTED) — no linked exit.
    if bail {
        e.cmp_ri32(Reg64::Rax, 2);
        let not_bail = e.jcc_rel32(XCond::Ne);
        emit_canonical_return(&mut e, STOP_UNSUPPORTED);
        let after = e.len();
        e.patch_rel32(not_bail, after);
    }
    if exits.len() == 2 {
        e.test_rr64(Reg64::Rax, Reg64::Rax);
        let to_taken = e.jcc_rel32(XCond::Ne);
        emit_canonical_linked_exit(&mut e, &mut pending, start_pc, exits[0]);
        let taken_label = e.len();
        e.patch_rel32(to_taken, taken_label);
        emit_canonical_linked_exit(&mut e, &mut pending, start_pc, exits[1]);
    } else {
        emit_canonical_linked_exit(&mut e, &mut pending, start_pc, exits[0]);
    }
    let link_sites = finish_link_sites(&mut e, pending, false);
    e.align_to(16);
    let body_off = e.len();
    e.raw_bytes(body);
    e.patch_rel32(call_imm, body_off);
    CompiledBlock {
        start_pc,
        end_pc,
        bytes: e.into_bytes(),
        instr_count,
        link_sites,
        linked_entry_offset: None,
    }
}

// ---- IR backend
//
// The AArch64 backend uses a real host-register allocator for IR. x86_64
// starts conservatively: every SSA value gets one 8-byte stack slot and
// each op uses caller-saved scratch regs. Unsupported IR ops return
// `None`, causing the caller to fall back to the direct x86_64 emitter.

fn try_compile_via_ir(
    start_pc: u64,
    end_pc: u64,
    ops: &[(Instr, u64, u64)],
    instr_count: u32,
    backend: BackendKind,
) -> Option<CompiledBlock> {
    let (term_instr, term_pc, term_length) = *ops.last()?;
    let term_spec = match term_instr {
        Instr::Beq { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: ir::Cond::EQ,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bne { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: ir::Cond::NE,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Blt { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: ir::Cond::LT,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bge { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: ir::Cond::GE,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bltu { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: ir::Cond::LO,
            rs1,
            rs2,
            taken_pc: term_pc.wrapping_add(imm as u64),
            fall_pc: term_pc.wrapping_add(term_length),
        },
        Instr::Bgeu { rs1, rs2, imm } => lower::TerminatorSpec::Branch {
            cond: ir::Cond::HS,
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
            target_pc: term_pc.wrapping_add(imm as u64) & !1,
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

    let body: Vec<(u64, Instr, u64)> = ops[..ops.len() - 1]
        .iter()
        .map(|(instr, pc, length)| (*pc, *instr, *length))
        .collect();

    // route big-enough blocks through the direct Cranelift path,
    // which — unlike `lower_to_ir` below — handles guest loads/stores (via
    // ContigArena fast-window checks) as well as the full RV64IM ALU set.
    // This is tried BEFORE lowering, since `lower_to_ir` bails outright on
    // memory / M-ext blocks (so the IR path never sees CPython's hot core).
    // Only blocks big enough to amortize the wrapper call + boundary
    // reload/spill route through (see `cranelift_backend::min_instrs`).
    #[cfg(feature = "cranelift")]
    if backend == BackendKind::ContigArena
        && instr_count >= crate::cranelift_backend::min_instrs()
    {
        crate::cranelift_backend::note_block();
        if let Some(cb) = crate::cranelift_backend::compile_direct_cranelift(
            start_pc, end_pc, &body, &term_spec, instr_count,
        ) {
            crate::cranelift_backend::note_hit();
            return Some(cb);
        }
    }

    let mut block = lower::lower_to_ir(start_pc, end_pc, &body, term_spec, instr_count)?;
    crate::cse::run(&mut block);
    crate::dce::run(&mut block);
    compile_ir_for(&block, backend)
}

/// [`compile_ir_for`] with [`BackendKind::ContigArena`].
pub fn compile_ir(block: &ir::Block) -> Option<CompiledBlock> {
    compile_ir_for(block, BackendKind::ContigArena)
}

/// Emit an IR block with every value in its own stack slot.
///
/// The code reads `ReadXreg` values from `cpu.xregs`, writes
/// [`live_out`](ir::Block::live_out), adds `instr_count` to `cpu.instret`,
/// sets `cpu.pc`, and leaves through linked exits. It never touches guest
/// memory, so the output works with either backend; `backend` is unused.
///
/// Returns `None` if the block contains `Load`, `Store`, `Mulh`, `Mulhsu`,
/// `Mulhu`, or any division or remainder op; if the terminator is
/// [`Indirect`](ir::Terminator::Indirect); if a branch condition is not one
/// of `EQ`, `NE`, `LT`, `GE`, `LO`, `HS`; or if the frame size overflows
/// `i32`.
pub fn compile_ir_for(block: &ir::Block, _backend: BackendKind) -> Option<CompiledBlock> {
    if matches!(block.terminator, ir::Terminator::Indirect { .. }) {
        return None;
    }

    let frame_size = ir_frame_size(block.ops.len())?;
    let mut e = Emit::new();
    let mut link_sites = Vec::new();

    emit_prologue_frame(&mut e, frame_size);

    for (idx, &op) in block.ops.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|p| ir::ValueId(p as u16));
        emit_ir_op(&mut e, idx, op, prev)?;
    }

    for &(xreg, value) in &block.live_out {
        load_ir_value(&mut e, value, Reg64::Rax);
        store_xreg_canonical(&mut e, xreg, Reg64::Rax);
    }
    emit_bump_instret(&mut e, block.instr_count);

    match block.terminator {
        ir::Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => {
            let cond = ir_cond_to_x(cond)?;
            load_ir_value(&mut e, lhs, Reg64::Rax);
            load_ir_value(&mut e, rhs, Reg64::Rcx);
            e.cmp_rr64(Reg64::Rax, Reg64::Rcx);
            let taken_jcc = e.jcc_rel32(cond);
            emit_set_pc_imm(&mut e, fall_pc);
            emit_linked_exit_frame(&mut e, &mut link_sites, fall_pc, frame_size);
            let taken_label = e.len();
            e.patch_rel32(taken_jcc, taken_label);
            emit_set_pc_imm(&mut e, taken_pc);
            emit_linked_exit_frame(&mut e, &mut link_sites, taken_pc, frame_size);
        }
        ir::Terminator::Jump { target_pc } => {
            emit_set_pc_imm(&mut e, target_pc);
            emit_linked_exit_frame(&mut e, &mut link_sites, target_pc, frame_size);
        }
        ir::Terminator::Indirect { .. } => return None,
    }

    let final_link_sites = finish_link_sites(&mut e, link_sites, false);
    Some(CompiledBlock {
        start_pc: block.start_pc,
        end_pc: block.end_pc,
        bytes: e.into_bytes(),
        instr_count: block.instr_count,
        link_sites: final_link_sites,
        linked_entry_offset: None,
    })
}

fn ir_frame_size(value_count: usize) -> Option<i32> {
    let value_bytes = i32::try_from(value_count).ok()?.checked_mul(8)?;
    let mut size = FRAME_SIZE.checked_add(value_bytes)?;
    if size % 16 != 8 {
        size = size.checked_add(8)?;
    }
    Some(size)
}

fn ir_value_off(value: ir::ValueId) -> i32 {
    FRAME_SIZE + (value.idx() as i32) * 8
}

fn emit_prologue_frame(e: &mut Emit, frame_size: i32) {
    e.sub_rsp_imm(frame_size);
    e.mov_mr64(Reg64::Rsp, FRAME_CPU, Reg64::Rdi);
    e.mov_mr64(Reg64::Rsp, FRAME_MEM, Reg64::Rsi);
}

fn emit_epilogue_frame(e: &mut Emit, frame_size: i32) {
    e.add_rsp_imm(frame_size);
}

fn emit_return_frame(e: &mut Emit, code: u64, frame_size: i32) {
    e.mov_ri64(Reg64::Rax, code);
    emit_epilogue_frame(e, frame_size);
    e.ret();
}

fn emit_linked_exit_frame(
    e: &mut Emit,
    link_sites: &mut Vec<PendingLinkSite>,
    target_pc: u64,
    frame_size: i32,
) {
    e.mov_rm64(Reg64::Rax, Reg64::Rdi, jit_link_budget_off());
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_before = e.jcc_rel32(XCond::E);
    e.sub_ri32(Reg64::Rax, 1);
    e.mov_mr64(Reg64::Rdi, jit_link_budget_off(), Reg64::Rax);
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_after = e.jcc_rel32(XCond::E);
    let disp_off = e.mov_rax_rip_disp32(0);
    restore_args(e);
    emit_epilogue_frame(e, frame_size);
    e.jmp_rax();
    let runtime_exit = e.len();
    e.patch_rel32(zero_before, runtime_exit);
    e.patch_rel32(zero_after, runtime_exit);
    emit_return_frame(e, STOP_NEXT_BLOCK, frame_size);
    link_sites.push(PendingLinkSite { disp_off, target_pc });
}

fn load_ir_value(e: &mut Emit, value: ir::ValueId, dst: Reg64) {
    e.mov_rm64(dst, Reg64::Rsp, ir_value_off(value));
}

fn store_ir_value(e: &mut Emit, idx: usize, src: Reg64) {
    let value = ir::ValueId(u16::try_from(idx).expect("ir block overflow"));
    e.mov_mr64(Reg64::Rsp, ir_value_off(value), src);
}

/// peephole: load `a` into RAX unless it is already there. Every IR op
/// leaves its result in RAX immediately before storing it to its slot, and the
/// next op's first read happens before RAX is clobbered — so when this op's
/// first operand is the previous op's value (`prev`), the slot reload is dead.
/// Only the first-operand-into-RAX load is elided; every other read still goes
/// through the slot, so the stack-slot model is otherwise unchanged.
fn load_first(e: &mut Emit, a: ir::ValueId, prev: Option<ir::ValueId>) {
    if prev.map(|p| p.idx()) != Some(a.idx()) {
        load_ir_value(e, a, Reg64::Rax);
    }
}

fn emit_ir_op(e: &mut Emit, idx: usize, op: ir::IrOp, prev: Option<ir::ValueId>) -> Option<()> {
    use ir::IrOp;
    match op {
        IrOp::ReadXreg(r) => load_xreg_canonical(e, Reg64::Rax, r),
        IrOp::ConstI64(c) => e.mov_ri64(Reg64::Rax, c as u64),

        IrOp::Add(a, b) => emit_ir_bin(e, a, b, Alu::Add, false, prev),
        IrOp::Sub(a, b) => emit_ir_bin(e, a, b, Alu::Sub, false, prev),
        IrOp::And(a, b) => emit_ir_bin(e, a, b, Alu::And, false, prev),
        IrOp::Or(a, b) => emit_ir_bin(e, a, b, Alu::Or, false, prev),
        IrOp::Xor(a, b) => emit_ir_bin(e, a, b, Alu::Xor, false, prev),
        IrOp::Mul(a, b) => emit_ir_bin(e, a, b, Alu::Mul, false, prev),

        IrOp::AddI(a, imm) => emit_ir_imm(e, a, imm, Alu::Add, false, prev),
        IrOp::AndI(a, imm) => emit_ir_imm(e, a, imm, Alu::And, false, prev),
        IrOp::OrI(a, imm) => emit_ir_imm(e, a, imm, Alu::Or, false, prev),
        IrOp::XorI(a, imm) => emit_ir_imm(e, a, imm, Alu::Xor, false, prev),

        IrOp::SltS(a, b) => emit_ir_slt(e, a, b, XCond::L, prev),
        IrOp::SltU(a, b) => emit_ir_slt(e, a, b, XCond::B, prev),
        IrOp::SltIS(a, imm) => emit_ir_slti(e, a, imm, XCond::L, prev),
        IrOp::SltIU(a, imm) => emit_ir_slti(e, a, imm, XCond::B, prev),

        IrOp::Sll(a, b) => emit_ir_shift(e, a, b, Shift::Shl, false, prev),
        IrOp::Srl(a, b) => emit_ir_shift(e, a, b, Shift::Shr, false, prev),
        IrOp::Sra(a, b) => emit_ir_shift(e, a, b, Shift::Sar, false, prev),
        IrOp::SllI(a, shamt) => emit_ir_shift_imm(e, a, shamt, Shift::Shl, false, prev),
        IrOp::SrlI(a, shamt) => emit_ir_shift_imm(e, a, shamt, Shift::Shr, false, prev),
        IrOp::SraI(a, shamt) => emit_ir_shift_imm(e, a, shamt, Shift::Sar, false, prev),

        IrOp::SllW(a, b) => emit_ir_shift(e, a, b, Shift::Shl, true, prev),
        IrOp::SrlW(a, b) => emit_ir_shift(e, a, b, Shift::Shr, true, prev),
        IrOp::SraW(a, b) => emit_ir_shift(e, a, b, Shift::Sar, true, prev),
        IrOp::SllIW(a, shamt) => emit_ir_shift_imm(e, a, shamt, Shift::Shl, true, prev),
        IrOp::SrlIW(a, shamt) => emit_ir_shift_imm(e, a, shamt, Shift::Shr, true, prev),
        IrOp::SraIW(a, shamt) => emit_ir_shift_imm(e, a, shamt, Shift::Sar, true, prev),

        IrOp::AddIW(a, imm) => emit_ir_imm(e, a, imm, Alu::Add, true, prev),
        IrOp::AddW(a, b) => emit_ir_bin(e, a, b, Alu::Add, true, prev),
        IrOp::SubW(a, b) => emit_ir_bin(e, a, b, Alu::Sub, true, prev),
        IrOp::MulW(a, b) => emit_ir_bin(e, a, b, Alu::Mul, true, prev),

        IrOp::Load { .. }
        | IrOp::Store { .. }
        | IrOp::Mulh(_, _)
        | IrOp::Mulhsu(_, _)
        | IrOp::Mulhu(_, _)
        | IrOp::Div(_, _)
        | IrOp::Divu(_, _)
        | IrOp::Rem(_, _)
        | IrOp::Remu(_, _)
        | IrOp::DivW(_, _)
        | IrOp::DivuW(_, _)
        | IrOp::RemW(_, _)
        | IrOp::RemuW(_, _) => return None,
    }
    store_ir_value(e, idx, Reg64::Rax);
    Some(())
}

fn emit_ir_bin(e: &mut Emit, a: ir::ValueId, b: ir::ValueId, op: Alu, word: bool, prev: Option<ir::ValueId>) {
    load_first(e, a, prev);
    load_ir_value(e, b, Reg64::Rcx);
    if word {
        match op {
            Alu::Add => e.add_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Sub => e.sub_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Mul => e.imul_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::And => e.and_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Or => e.or_rr32(Reg64::Rax, Reg64::Rcx),
            Alu::Xor => e.xor_rr32(Reg64::Rax, Reg64::Rcx),
        }
        e.cdqe();
    } else {
        match op {
            Alu::Add => e.add_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Sub => e.sub_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Mul => e.imul_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::And => e.and_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Or => e.or_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Xor => e.xor_rr64(Reg64::Rax, Reg64::Rcx),
        }
    }
}

fn emit_ir_imm(e: &mut Emit, a: ir::ValueId, imm: i64, op: Alu, word: bool, prev: Option<ir::ValueId>) {
    load_first(e, a, prev);
    if word {
        match op {
            Alu::Add => e.add_ri32_32(Reg64::Rax, imm as i32),
            Alu::Sub => e.sub_ri32_32(Reg64::Rax, imm as i32),
            Alu::And => e.and_ri32_32(Reg64::Rax, imm as i32),
            Alu::Or => e.or_ri32_32(Reg64::Rax, imm as i32),
            Alu::Xor => e.xor_ri32_32(Reg64::Rax, imm as i32),
            Alu::Mul => {
                e.mov_ri64(Reg64::Rcx, imm as u64);
                e.imul_rr32(Reg64::Rax, Reg64::Rcx);
            }
        }
        e.cdqe();
    } else if let Ok(imm32) = i32::try_from(imm) {
        match op {
            Alu::Add => e.add_ri32(Reg64::Rax, imm32),
            Alu::Sub => e.sub_ri32(Reg64::Rax, imm32),
            Alu::And => e.and_ri32(Reg64::Rax, imm32),
            Alu::Or => e.or_ri32(Reg64::Rax, imm32),
            Alu::Xor => e.xor_ri32(Reg64::Rax, imm32),
            Alu::Mul => {
                e.mov_ri64(Reg64::Rcx, imm as u64);
                e.imul_rr64(Reg64::Rax, Reg64::Rcx);
            }
        }
    } else {
        e.mov_ri64(Reg64::Rcx, imm as u64);
        match op {
            Alu::Add => e.add_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Sub => e.sub_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::And => e.and_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Or => e.or_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Xor => e.xor_rr64(Reg64::Rax, Reg64::Rcx),
            Alu::Mul => e.imul_rr64(Reg64::Rax, Reg64::Rcx),
        }
    }
}

fn emit_ir_slt(e: &mut Emit, a: ir::ValueId, b: ir::ValueId, cond: XCond, prev: Option<ir::ValueId>) {
    load_first(e, a, prev);
    load_ir_value(e, b, Reg64::Rcx);
    emit_cmp_set(e, cond);
}

fn emit_ir_slti(e: &mut Emit, a: ir::ValueId, imm: i64, cond: XCond, prev: Option<ir::ValueId>) {
    load_first(e, a, prev);
    e.mov_ri64(Reg64::Rcx, imm as u64);
    emit_cmp_set(e, cond);
}

fn emit_ir_shift(e: &mut Emit, a: ir::ValueId, b: ir::ValueId, op: Shift, word: bool, prev: Option<ir::ValueId>) {
    load_first(e, a, prev);
    load_ir_value(e, b, Reg64::Rcx);
    if word {
        e.shift_rcl32(Reg64::Rax, op);
        e.cdqe();
    } else {
        e.shift_rcl64(Reg64::Rax, op);
    }
}

fn emit_ir_shift_imm(e: &mut Emit, a: ir::ValueId, shamt: u8, op: Shift, word: bool, prev: Option<ir::ValueId>) {
    load_first(e, a, prev);
    if word {
        e.shift_ri32(Reg64::Rax, op, shamt);
        e.cdqe();
    } else {
        e.shift_ri64(Reg64::Rax, op, shamt);
    }
}

fn ir_cond_to_x(cond: ir::Cond) -> Option<XCond> {
    match cond {
        ir::Cond::EQ => Some(XCond::E),
        ir::Cond::NE => Some(XCond::Ne),
        ir::Cond::LO => Some(XCond::B),
        ir::Cond::HS => Some(XCond::Ae),
        ir::Cond::LT => Some(XCond::L),
        ir::Cond::GE => Some(XCond::Ge),
        _ => None,
    }
}

struct PendingLinkSite {
    disp_off: usize,
    target_pc: u64,
}

/// Fixed register-resident ABI for direct-emitter chains. The chosen guest
/// registers are the six most common non-zero operands in a static CPython
/// 3.12 RV64 text scan that also fit x86_64's callee-saved register set.
fn resident_host_reg(idx: u8) -> Option<Reg64> {
    match idx {
        2 => Some(Reg64::Rbx),  // sp
        8 => Some(Reg64::Rbp),  // s0 / fp
        10 => Some(Reg64::R12), // a0
        11 => Some(Reg64::R13), // a1
        14 => Some(Reg64::R14), // a4
        15 => Some(Reg64::R15), // a5
        _ => None,
    }
}

fn spill_resident(e: &mut Emit) {
    for (guest, host) in [
        (2, Reg64::Rbx),
        (8, Reg64::Rbp),
        (10, Reg64::R12),
        (11, Reg64::R13),
        (14, Reg64::R14),
        (15, Reg64::R15),
    ] {
        e.mov_mr64(Reg64::Rdi, xreg_off(guest), host);
    }
}

fn reload_resident(e: &mut Emit) {
    for (guest, host) in [
        (2, Reg64::Rbx),
        (8, Reg64::Rbp),
        (10, Reg64::R12),
        (11, Reg64::R13),
        (14, Reg64::R14),
        (15, Reg64::R15),
    ] {
        e.mov_rm64(host, Reg64::Rdi, xreg_off(guest));
    }
}

fn load_xreg(e: &mut Emit, dst: Reg64, idx: u8) {
    if idx == 0 {
        e.xor_rr64(dst, dst);
    } else if e.resident
        && let Some(host) = resident_host_reg(idx)
    {
        if dst != host {
            e.mov_rr64(dst, host);
        }
    } else {
        e.mov_rm64(dst, Reg64::Rdi, xreg_off(idx));
    }
}

fn store_xreg(e: &mut Emit, idx: u8, src: Reg64) {
    if e.resident
        && let Some(host) = resident_host_reg(idx)
    {
        if src != host {
            e.mov_rr64(host, src);
        }
    } else if idx != 0 {
        e.mov_mr64(Reg64::Rdi, xreg_off(idx), src);
    }
}

fn write_xreg_imm(e: &mut Emit, idx: u8, value: u64) {
    if e.resident
        && let Some(host) = resident_host_reg(idx)
    {
        e.mov_ri64(host, value);
    } else if idx != 0 {
        e.mov_ri64(Reg64::Rax, value);
        store_xreg(e, idx, Reg64::Rax);
    }
}

fn load_xreg_canonical(e: &mut Emit, dst: Reg64, idx: u8) {
    if idx == 0 {
        e.xor_rr64(dst, dst);
    } else {
        e.mov_rm64(dst, Reg64::Rdi, xreg_off(idx));
    }
}

fn store_xreg_canonical(e: &mut Emit, idx: u8, src: Reg64) {
    if idx != 0 {
        e.mov_mr64(Reg64::Rdi, xreg_off(idx), src);
    }
}

/// x86-64 general-purpose register; the discriminant is its 4-bit encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Reg64 {
    /// Accumulator / return register.
    Rax = 0,
    /// Counter register.
    Rcx = 1,
    /// Data register.
    Rdx = 2,
    /// Base register.
    Rbx = 3,
    /// Stack pointer.
    Rsp = 4,
    /// Frame pointer.
    Rbp = 5,
    /// Source index.
    Rsi = 6,
    /// Destination index / first SysV integer argument.
    Rdi = 7,
    /// Extended register r8.
    R8 = 8,
    /// Extended register r9.
    R9 = 9,
    /// Extended register r10.
    R10 = 10,
    /// Extended register r11.
    R11 = 11,
    /// Extended register r12.
    R12 = 12,
    /// Extended register r13.
    R13 = 13,
    /// Extended register r14.
    R14 = 14,
    /// Extended register r15.
    R15 = 15,
}

impl Reg64 {
    #[inline]
    const fn low3(self) -> u8 {
        (self as u8) & 0b111
    }

    #[inline]
    const fn high(self) -> bool {
        ((self as u8) & 0b1000) != 0
    }
}

#[derive(Clone, Copy)]
enum XCond {
    E,
    Ne,
    B,
    Ae,
    L,
    Ge,
}

impl XCond {
    const fn opcode(self) -> u8 {
        match self {
            XCond::E => 0x84,
            XCond::Ne => 0x85,
            XCond::B => 0x82,
            XCond::Ae => 0x83,
            XCond::L => 0x8c,
            XCond::Ge => 0x8d,
        }
    }

    const fn setcc_opcode(self) -> u8 {
        match self {
            XCond::E => 0x94,
            XCond::Ne => 0x95,
            XCond::B => 0x92,
            XCond::Ae => 0x93,
            XCond::L => 0x9c,
            XCond::Ge => 0x9d,
        }
    }
}

/// Append-only x86-64 instruction encoder. Each method appends one
/// instruction with a 32-bit displacement or immediate where applicable.
#[derive(Clone, Debug, Default)]
pub struct Emit {
    bytes: Vec<u8>,
    resident: bool,
}

impl Emit {
    /// Start an empty emitter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_resident(resident: bool) -> Self {
        Self {
            bytes: Vec::new(),
            resident,
        }
    }

    /// Borrow emitted bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consume the emitter and return its byte buffer.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Number of emitted bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True when no bytes have been emitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Emit `ret`.
    pub fn ret(&mut self) {
        self.bytes.push(0xc3);
    }

    /// Emit `call rel32` with displacement 0 and return the byte offset of the
    /// displacement. The caller must overwrite those 4 bytes with
    /// `target - (offset + 4)` (little-endian `i32`) before the code runs.
    #[cfg(feature = "cranelift")]
    pub fn call_rel32(&mut self) -> usize {
        self.bytes.push(0xe8);
        let off = self.bytes.len();
        self.bytes.extend_from_slice(&[0; 4]);
        off
    }

    /// Append already-encoded machine code unchanged.
    #[cfg(feature = "cranelift")]
    pub fn raw_bytes(&mut self, b: &[u8]) {
        self.bytes.extend_from_slice(b);
    }

    /// `cmp dst, imm32` (64-bit).
    #[cfg(feature = "cranelift")]
    fn cmp_ri32(&mut self, dst: Reg64, imm: i32) {
        self.binop_ri32(7, true, dst, imm);
    }

    /// Emit `mov dst, imm64`.
    pub fn mov_ri64(&mut self, dst: Reg64, imm: u64) {
        self.rex(true, false, false, dst.high());
        self.bytes.push(0xb8 + dst.low3());
        self.bytes.extend_from_slice(&imm.to_le_bytes());
    }

    /// Emit `mov dst, src`.
    pub fn mov_rr64(&mut self, dst: Reg64, src: Reg64) {
        self.rex(true, src.high(), false, dst.high());
        self.bytes.push(0x89);
        self.modrm(0b11, src.low3(), dst.low3());
    }

    /// Emit `mov dst32, src32`, which zeroes bits 63..32 of `dst`.
    pub fn mov_rr32(&mut self, dst: Reg64, src: Reg64) {
        self.rex(false, src.high(), false, dst.high());
        self.bytes.push(0x89);
        self.modrm(0b11, src.low3(), dst.low3());
    }

    /// Emit `mov dst, [base + disp32]`.
    pub fn mov_rm64(&mut self, dst: Reg64, base: Reg64, disp: i32) {
        self.rex(true, dst.high(), false, base.high());
        self.bytes.push(0x8b);
        self.modrm_mem_disp32(dst.low3(), base, disp);
    }

    /// Emit `mov [base + disp32], src`.
    pub fn mov_mr64(&mut self, base: Reg64, disp: i32, src: Reg64) {
        self.rex(true, src.high(), false, base.high());
        self.bytes.push(0x89);
        self.modrm_mem_disp32(src.low3(), base, disp);
    }

    /// Emit `mov [base + disp32], src8`.
    fn mov_mr8(&mut self, base: Reg64, disp: i32, src: Reg64) {
        self.rex(false, src.high(), false, base.high());
        self.bytes.push(0x88);
        self.modrm_mem_disp32(src.low3(), base, disp);
    }

    /// Emit `mov [base + disp32], src16`.
    fn mov_mr16(&mut self, base: Reg64, disp: i32, src: Reg64) {
        self.bytes.push(0x66);
        self.rex(false, src.high(), false, base.high());
        self.bytes.push(0x89);
        self.modrm_mem_disp32(src.low3(), base, disp);
    }

    /// Emit `mov [base + disp32], src32`.
    fn mov_mr32(&mut self, base: Reg64, disp: i32, src: Reg64) {
        self.rex(false, src.high(), false, base.high());
        self.bytes.push(0x89);
        self.modrm_mem_disp32(src.low3(), base, disp);
    }

    /// Emit `mov eax, [base + disp32]`, zero-extending into RAX.
    fn mov_rax_m32(&mut self, base: Reg64, disp: i32) {
        self.rex(false, false, false, base.high());
        self.bytes.push(0x8b);
        self.modrm_mem_disp32(Reg64::Rax.low3(), base, disp);
    }

    /// Emit `mov rax, [rip + disp32]` and return the byte offset of the
    /// displacement field. `disp` is relative to the end of the instruction,
    /// which is the returned offset plus 4.
    pub fn mov_rax_rip_disp32(&mut self, disp: i32) -> usize {
        self.bytes.extend_from_slice(&[0x48, 0x8b, 0x05]);
        let off = self.bytes.len();
        self.bytes.extend_from_slice(&disp.to_le_bytes());
        off
    }

    fn add_rr64(&mut self, dst: Reg64, src: Reg64) { self.binop_rr64(0x01, dst, src); }
    fn sub_rr64(&mut self, dst: Reg64, src: Reg64) { self.binop_rr64(0x29, dst, src); }
    fn and_rr64(&mut self, dst: Reg64, src: Reg64) { self.binop_rr64(0x21, dst, src); }
    fn or_rr64(&mut self, dst: Reg64, src: Reg64) { self.binop_rr64(0x09, dst, src); }
    fn xor_rr64(&mut self, dst: Reg64, src: Reg64) { self.binop_rr64(0x31, dst, src); }

    fn add_rr32(&mut self, dst: Reg64, src: Reg64) { self.binop_rr32(0x01, dst, src); }
    fn sub_rr32(&mut self, dst: Reg64, src: Reg64) { self.binop_rr32(0x29, dst, src); }
    fn and_rr32(&mut self, dst: Reg64, src: Reg64) { self.binop_rr32(0x21, dst, src); }
    fn or_rr32(&mut self, dst: Reg64, src: Reg64) { self.binop_rr32(0x09, dst, src); }
    fn xor_rr32(&mut self, dst: Reg64, src: Reg64) { self.binop_rr32(0x31, dst, src); }

    fn add_ri32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(0, true, dst, imm); }
    fn sub_ri32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(5, true, dst, imm); }
    fn and_ri32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(4, true, dst, imm); }
    fn or_ri32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(1, true, dst, imm); }
    fn xor_ri32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(6, true, dst, imm); }
    fn add_ri32_32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(0, false, dst, imm); }
    fn sub_ri32_32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(5, false, dst, imm); }
    fn and_ri32_32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(4, false, dst, imm); }
    fn or_ri32_32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(1, false, dst, imm); }
    fn xor_ri32_32(&mut self, dst: Reg64, imm: i32) { self.binop_ri32(6, false, dst, imm); }

    fn add_m64_imm32(&mut self, base: Reg64, disp: i32, imm: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.push(0x81);
        self.modrm_mem_disp32(0, base, disp);
        self.bytes.extend_from_slice(&imm.to_le_bytes());
    }

    fn sub_rsp_imm8(&mut self, imm: u8) {
        self.bytes.extend_from_slice(&[0x48, 0x83, 0xec, imm]);
    }

    fn add_rsp_imm8(&mut self, imm: u8) {
        self.bytes.extend_from_slice(&[0x48, 0x83, 0xc4, imm]);
    }

    fn sub_rsp_imm32(&mut self, imm: i32) {
        self.bytes.extend_from_slice(&[0x48, 0x81, 0xec]);
        self.bytes.extend_from_slice(&imm.to_le_bytes());
    }

    fn add_rsp_imm32(&mut self, imm: i32) {
        self.bytes.extend_from_slice(&[0x48, 0x81, 0xc4]);
        self.bytes.extend_from_slice(&imm.to_le_bytes());
    }

    fn sub_rsp_imm(&mut self, imm: i32) {
        // `83 /5 ib` sign-extends the imm8, so the short form is only valid
        // for sizes that fit in a *signed* byte (-128..=127). Selecting on
        // `u8` let 128..=255 through as an 8-bit form where e.g. 136 (0x88)
        // sign-extends to -120 — `sub rsp, -120` moved RSP the wrong way and
        // corrupted the caller's stack (release-only crash; guest state stayed
        // correct so it slipped past the differential test). Select on `i8`.
        if let Ok(imm8) = i8::try_from(imm) {
            self.sub_rsp_imm8(imm8 as u8);
        } else {
            self.sub_rsp_imm32(imm);
        }
    }

    fn add_rsp_imm(&mut self, imm: i32) {
        if let Ok(imm8) = i8::try_from(imm) {
            self.add_rsp_imm8(imm8 as u8);
        } else {
            self.add_rsp_imm32(imm);
        }
    }

    fn imul_rr64(&mut self, dst: Reg64, src: Reg64) {
        self.rex(true, dst.high(), false, src.high());
        self.bytes.extend_from_slice(&[0x0f, 0xaf]);
        self.modrm(0b11, dst.low3(), src.low3());
    }

    fn imul_rr32(&mut self, dst: Reg64, src: Reg64) {
        self.rex(false, dst.high(), false, src.high());
        self.bytes.extend_from_slice(&[0x0f, 0xaf]);
        self.modrm(0b11, dst.low3(), src.low3());
    }

    fn cmp_rr64(&mut self, lhs: Reg64, rhs: Reg64) {
        self.rex(true, rhs.high(), false, lhs.high());
        self.bytes.push(0x39);
        self.modrm(0b11, rhs.low3(), lhs.low3());
    }

    fn test_rr64(&mut self, lhs: Reg64, rhs: Reg64) {
        self.rex(true, rhs.high(), false, lhs.high());
        self.bytes.push(0x85);
        self.modrm(0b11, rhs.low3(), lhs.low3());
    }

    fn setcc_al(&mut self, cond: XCond) {
        self.bytes.extend_from_slice(&[0x0f, cond.setcc_opcode(), 0xc0]);
    }

    fn movzx_rax_al(&mut self) {
        self.bytes.extend_from_slice(&[0x48, 0x0f, 0xb6, 0xc0]);
    }

    fn movsx_rax_al(&mut self) {
        self.bytes.extend_from_slice(&[0x48, 0x0f, 0xbe, 0xc0]);
    }

    fn movsx_rax_ax(&mut self) {
        self.bytes.extend_from_slice(&[0x48, 0x0f, 0xbf, 0xc0]);
    }

    fn movzx_rax_m8(&mut self, base: Reg64, disp: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.extend_from_slice(&[0x0f, 0xb6]);
        self.modrm_mem_disp32(Reg64::Rax.low3(), base, disp);
    }

    fn movzx_rax_m16(&mut self, base: Reg64, disp: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.extend_from_slice(&[0x0f, 0xb7]);
        self.modrm_mem_disp32(Reg64::Rax.low3(), base, disp);
    }

    fn movsx_rax_m8(&mut self, base: Reg64, disp: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.extend_from_slice(&[0x0f, 0xbe]);
        self.modrm_mem_disp32(Reg64::Rax.low3(), base, disp);
    }

    fn movsx_rax_m16(&mut self, base: Reg64, disp: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.extend_from_slice(&[0x0f, 0xbf]);
        self.modrm_mem_disp32(Reg64::Rax.low3(), base, disp);
    }

    fn movsxd_rax_m32(&mut self, base: Reg64, disp: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.push(0x63);
        self.modrm_mem_disp32(Reg64::Rax.low3(), base, disp);
    }

    fn shift_ri64(&mut self, dst: Reg64, op: Shift, imm: u8) {
        self.shift_ri(true, dst, op, imm);
    }

    fn shift_ri32(&mut self, dst: Reg64, op: Shift, imm: u8) {
        self.shift_ri(false, dst, op, imm);
    }

    fn shift_rcl64(&mut self, dst: Reg64, op: Shift) {
        self.shift_rcl(true, dst, op);
    }

    fn shift_rcl32(&mut self, dst: Reg64, op: Shift) {
        self.shift_rcl(false, dst, op);
    }

    fn cdqe(&mut self) {
        self.bytes.extend_from_slice(&[0x48, 0x98]);
    }

    fn jcc_rel32(&mut self, cond: XCond) -> usize {
        self.bytes.extend_from_slice(&[0x0f, cond.opcode()]);
        let off = self.bytes.len();
        self.bytes.extend_from_slice(&0i32.to_le_bytes());
        off
    }

    fn jmp_rel32(&mut self) -> usize {
        self.bytes.push(0xe9);
        let off = self.bytes.len();
        self.bytes.extend_from_slice(&0i32.to_le_bytes());
        off
    }

    fn jmp_rax(&mut self) {
        self.bytes.extend_from_slice(&[0xff, 0xe0]);
    }

    fn call_rax(&mut self) {
        self.bytes.extend_from_slice(&[0xff, 0xd0]);
    }

    fn raw_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn align_to(&mut self, align: usize) {
        while !self.bytes.len().is_multiple_of(align) {
            self.bytes.push(0x90);
        }
    }

    fn patch_rel32(&mut self, imm_off: usize, target: usize) {
        let next = imm_off + 4;
        let disp = target as i64 - next as i64;
        self.patch_i32(imm_off, disp as i32);
    }

    fn patch_i32(&mut self, off: usize, value: i32) {
        self.bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn binop_rr64(&mut self, opcode: u8, dst: Reg64, src: Reg64) {
        self.rex(true, src.high(), false, dst.high());
        self.bytes.push(opcode);
        self.modrm(0b11, src.low3(), dst.low3());
    }

    fn binop_rr32(&mut self, opcode: u8, dst: Reg64, src: Reg64) {
        self.rex(false, src.high(), false, dst.high());
        self.bytes.push(opcode);
        self.modrm(0b11, src.low3(), dst.low3());
    }

    fn binop_ri32(&mut self, ext: u8, w: bool, dst: Reg64, imm: i32) {
        self.rex(w, false, false, dst.high());
        self.bytes.push(0x81);
        self.modrm(0b11, ext, dst.low3());
        self.bytes.extend_from_slice(&imm.to_le_bytes());
    }

    fn shift_ri(&mut self, w: bool, dst: Reg64, op: Shift, imm: u8) {
        self.rex(w, false, false, dst.high());
        self.bytes.push(0xc1);
        self.modrm(0b11, shift_ext(op), dst.low3());
        self.bytes.push(imm);
    }

    fn shift_rcl(&mut self, w: bool, dst: Reg64, op: Shift) {
        self.rex(w, false, false, dst.high());
        self.bytes.push(0xd3);
        self.modrm(0b11, shift_ext(op), dst.low3());
    }

    #[inline]
    // The four bools mirror the REX prefix bit fields (W/R/X/B).
    #[allow(clippy::fn_params_excessive_bools)]
    fn rex(&mut self, w: bool, r: bool, x: bool, b: bool) {
        let byte = 0x40
            | (u8::from(w) << 3)
            | (u8::from(r) << 2)
            | (u8::from(x) << 1)
            | u8::from(b);
        self.bytes.push(byte);
    }

    #[inline]
    fn modrm(&mut self, mode: u8, reg: u8, rm: u8) {
        self.bytes
            .push((mode << 6) | ((reg & 0b111) << 3) | (rm & 0b111));
    }

    fn modrm_mem_disp32(&mut self, reg: u8, base: Reg64, disp: i32) {
        self.modrm(0b10, reg, base.low3());
        if base.low3() == Reg64::Rsp.low3() {
            self.bytes.push(0x24);
        }
        self.bytes.extend_from_slice(&disp.to_le_bytes());
    }
}

const fn shift_ext(op: Shift) -> u8 {
    match op {
        Shift::Shl => 4,
        Shift::Shr => 5,
        Shift::Sar => 7,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackendKind, Emit, Reg64, STOP_NEXT_BLOCK, STOP_UNSUPPORTED, compile_block,
        compile_block_for,
    };
    use crate::{lower, ExecMem};
    use risky_core::cpu::{IbcEntry, ibc_bucket};
    use risky_core::decode::Instr;
    use risky_core::{Cpu64, GuestMemory, Predecoded, PredecodedRegion};
    use risky_core::JIT_LINK_BUDGET;

    fn run0(bytes: &[u8]) -> u64 {
        let mut mem = ExecMem::alloc(bytes.len()).unwrap();
        mem.write(bytes);
        mem.finalize();
        let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
        f()
    }

    fn run1(bytes: &[u8], arg: u64) -> u64 {
        let mut mem = ExecMem::alloc(bytes.len()).unwrap();
        mem.write(bytes);
        mem.finalize();
        let f: extern "C" fn(u64) -> u64 = unsafe { mem.as_fn() };
        f(arg)
    }

    #[test]
    fn emits_return_constant() {
        let mut e = Emit::new();
        e.mov_ri64(Reg64::Rax, 0x1234);
        e.ret();
        assert_eq!(run0(e.bytes()), 0x1234);
    }

    #[test]
    fn emits_sysv_first_arg_identity() {
        let mut e = Emit::new();
        e.mov_rr64(Reg64::Rax, Reg64::Rdi);
        e.ret();
        assert_eq!(run1(e.bytes(), 99), 99);
    }

    #[test]
    fn emits_extended_register_encoding() {
        let mut e = Emit::new();
        e.mov_ri64(Reg64::R8, 0x55);
        e.mov_rr64(Reg64::Rax, Reg64::R8);
        e.ret();
        assert_eq!(run0(e.bytes()), 0x55);
    }

    #[test]
    fn compiles_basic_rv64i_block() {
        let mut pre = Predecoded::new();
        // addi a0, x0, 41; addi a0, a0, 1; ebreak
        let words = [0x02900513u32, 0x00150513u32, 0x00100073u32];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        pre.push_region(PredecodedRegion::from_bytes(0x1000, &bytes));
        let block = compile_block(&pre, 0x1000).expect("compile");
        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut risky_memory::ContigArena) -> u64 =
            unsafe { mem.as_fn() };
        let mut cpu = Cpu64::new();
        cpu.pc = 0x1000;
        cpu.jit_link_budget = JIT_LINK_BUDGET;
        let mut arena = risky_memory::ContigArena::new(0, 4096);
        let stop = f(&raw mut cpu, &raw mut arena);
        assert_eq!(stop, STOP_UNSUPPORTED);
        assert_eq!(cpu.xregs[10], 42);
        assert_eq!(cpu.pc, 0x1008);
        assert_eq!(cpu.instret, 2);
    }

    #[test]
    fn jalr_inline_cache_hits_and_collision_misses() {
        const SOURCE_PC: u64 = 0x1000;
        const TARGET_PC: u64 = 0x1080;
        const COLLIDING_PC: u64 = TARGET_PC + 128;

        let mut pre = Predecoded::new();
        // Seven nops + jalr ra, 0(t0): long enough to select the resident ABI.
        let source_words = [
            0x0000_0013u32,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0002_80e7,
        ];
        let source_bytes: Vec<u8> = source_words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        pre.push_region(PredecodedRegion::from_bytes(
            SOURCE_PC,
            &source_bytes,
        ));
        // Seven nops + addi a0, x0, 42; ebreak.
        let target_words = [
            0x0000_0013u32,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x02a0_0513,
            0x0010_0073,
        ];
        let target_bytes: Vec<u8> = target_words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        pre.push_region(PredecodedRegion::from_bytes(TARGET_PC, &target_bytes));

        let source = compile_block(&pre, SOURCE_PC).expect("compile JALR source");
        let target = compile_block(&pre, TARGET_PC).expect("compile target");
        let target_linked_offset = target
            .linked_entry_offset
            .expect("direct target has resident entry");
        let mut source_mem = ExecMem::alloc(source.bytes.len()).unwrap();
        source_mem.write(&source.bytes);
        source_mem.finalize();
        let mut target_mem = ExecMem::alloc(target.bytes.len()).unwrap();
        target_mem.write(&target.bytes);
        target_mem.finalize();
        let source_fn: extern "C" fn(
            *mut Cpu64,
            *mut risky_memory::ContigArena,
        ) -> u64 = unsafe { source_mem.as_fn() };
        let target_fn: extern "C" fn(
            *mut Cpu64,
            *mut risky_memory::ContigArena,
        ) -> u64 = unsafe { target_mem.as_fn() };
        let target_linked_fn = target_fn as usize + target_linked_offset;

        let mut arena = risky_memory::ContigArena::new(0, 4096);
        let mut cpu = Cpu64::new();
        cpu.pc = SOURCE_PC;
        cpu.xregs[5] = TARGET_PC;
        cpu.jit_link_budget = 2;
        cpu.resident_ibc[ibc_bucket(TARGET_PC)] = IbcEntry {
            target_pc: TARGET_PC,
            entry: target_linked_fn as u64,
        };

        // One native call executes both blocks: the JALR probe tail-calls
        // the cached target instead of returning STOP_NEXT_BLOCK.
        assert_eq!(
            source_fn(&raw mut cpu, &raw mut arena),
            STOP_UNSUPPORTED
        );
        assert_eq!(cpu.xregs[1], SOURCE_PC + 32);
        assert_eq!(cpu.xregs[10], 42);
        assert_eq!(cpu.pc, TARGET_PC + 32);
        assert_eq!(cpu.instret, 16);

        // A tag collision must not jump to the wrong native block.
        assert_eq!(ibc_bucket(TARGET_PC), ibc_bucket(COLLIDING_PC));
        cpu = Cpu64::new();
        cpu.pc = SOURCE_PC;
        cpu.xregs[5] = TARGET_PC;
        cpu.jit_link_budget = 2;
        cpu.resident_ibc[ibc_bucket(TARGET_PC)] = IbcEntry {
            target_pc: COLLIDING_PC,
            entry: target_linked_fn as u64,
        };
        assert_eq!(
            source_fn(&raw mut cpu, &raw mut arena),
            STOP_NEXT_BLOCK
        );
        assert_eq!(cpu.xregs[10], 0);
        assert_eq!(cpu.pc, TARGET_PC);
        assert_eq!(cpu.instret, 8);

        // Budget exhaustion is the edge-profiler safepoint: it publishes
        // the exact indirect edge without entering the target.
        cpu = Cpu64::new();
        cpu.pc = SOURCE_PC;
        cpu.xregs[5] = TARGET_PC;
        cpu.jit_link_budget = 1;
        cpu.resident_ibc[ibc_bucket(TARGET_PC)] = IbcEntry {
            target_pc: TARGET_PC,
            entry: target_linked_fn as u64,
        };
        assert_eq!(
            source_fn(&raw mut cpu, &raw mut arena),
            STOP_NEXT_BLOCK
        );
        assert_eq!(cpu.jit_edge_from, SOURCE_PC + 28);
        assert_eq!(cpu.jit_edge_to, TARGET_PC);
        assert_eq!(cpu.jit_edge_seq, 1);
    }

    #[test]
    fn jalr_target_zero_is_not_a_false_hit_in_an_empty_cache() {
        let mut pre = Predecoded::new();
        let source_words = [
            0x0000_0013u32,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0000_0013,
            0x0002_80e7,
        ];
        let source_bytes: Vec<u8> = source_words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        pre.push_region(PredecodedRegion::from_bytes(
            0x1000,
            &source_bytes,
        ));
        let source = compile_block(&pre, 0x1000).expect("compile JALR source");
        let mut source_mem = ExecMem::alloc(source.bytes.len()).unwrap();
        source_mem.write(&source.bytes);
        source_mem.finalize();
        let source_fn: extern "C" fn(
            *mut Cpu64,
            *mut risky_memory::ContigArena,
        ) -> u64 = unsafe { source_mem.as_fn() };
        let mut cpu = Cpu64::new();
        cpu.pc = 0x1000;
        cpu.xregs[5] = 0;
        cpu.jit_link_budget = 2;
        let mut arena = risky_memory::ContigArena::new(0, 4096);

        assert_eq!(
            source_fn(&raw mut cpu, &raw mut arena),
            STOP_NEXT_BLOCK
        );
        assert_eq!(cpu.pc, 0);
        assert_eq!(cpu.instret, 8);
    }

    #[test]
    fn compiles_ir_alu_jump_block() {
        let body = [
            (0x1000, Instr::Addi { rd: 10, rs1: 0, imm: 41 }, 4),
            (0x1004, Instr::Addi { rd: 10, rs1: 10, imm: 1 }, 4),
        ];
        let term = lower::TerminatorSpec::Jump {
            target_pc: 0x100c,
            link_reg: 0,
            link_pc: 0,
        };
        let mut block = lower::lower_to_ir(0x1000, 0x100c, &body, term, 3).unwrap();
        crate::cse::run(&mut block);
        crate::dce::run(&mut block);
        let compiled = super::compile_ir(&block).expect("compile ir");
        let mut mem = ExecMem::alloc(compiled.bytes.len()).unwrap();
        mem.write(&compiled.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut risky_memory::ContigArena) -> u64 =
            unsafe { mem.as_fn() };
        let mut cpu = Cpu64::new();
        cpu.pc = 0x1000;
        cpu.jit_link_budget = JIT_LINK_BUDGET;
        let mut arena = risky_memory::ContigArena::new(0, 4096);
        let stop = f(&raw mut cpu, &raw mut arena);
        assert_eq!(stop, STOP_NEXT_BLOCK);
        assert_eq!(cpu.xregs[10], 42);
        assert_eq!(cpu.pc, 0x100c);
        assert_eq!(cpu.instret, 3);
    }

    #[test]
    fn compiles_load_store_helpers() {
        let mut pre = Predecoded::new();
        // addi t0, x0, 128; addi t1, x0, 42; sd t1, 0(t0); ld a0, 0(t0); ebreak
        let words = [
            0x08000293u32,
            0x02a00313u32,
            0x0062b023u32,
            0x0002b503u32,
            0x00100073u32,
        ];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        pre.push_region(PredecodedRegion::from_bytes(0x1000, &bytes));
        let block = compile_block(&pre, 0x1000).expect("compile");
        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut risky_memory::ContigArena) -> u64 =
            unsafe { mem.as_fn() };
        let mut cpu = Cpu64::new();
        cpu.pc = 0x1000;
        cpu.jit_link_budget = JIT_LINK_BUDGET;
        let mut arena = risky_memory::ContigArena::new(0, 4096);
        arena.map(0, 4096, risky_core::Perm::RW).unwrap();
        let stop = f(&raw mut cpu, &raw mut arena);
        assert_eq!(stop, STOP_UNSUPPORTED);
        assert_eq!(cpu.xregs[10], 42);
        assert_eq!(arena.read_u64(128).unwrap(), 42);
        assert_eq!(cpu.pc, 0x1010);
        assert_eq!(cpu.instret, 4);
    }

    #[test]
    fn compiles_sparse_load_store_helpers() {
        let mut pre = Predecoded::new();
        // addi t0, x0, 128; addi t1, x0, 42; sd t1, 0(t0); ld a0, 0(t0); ebreak
        let words = [
            0x08000293u32,
            0x02a00313u32,
            0x0062b023u32,
            0x0002b503u32,
            0x00100073u32,
        ];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        pre.push_region(PredecodedRegion::from_bytes(0x1000, &bytes));
        let block =
            compile_block_for(&pre, 0x1000, BackendKind::SparsePages).expect("compile");
        let mut mem = ExecMem::alloc(block.bytes.len()).unwrap();
        mem.write(&block.bytes);
        mem.finalize();
        let f: extern "C" fn(*mut Cpu64, *mut risky_memory::SparsePages) -> u64 =
            unsafe { mem.as_fn() };
        let mut cpu = Cpu64::new();
        cpu.pc = 0x1000;
        cpu.jit_link_budget = JIT_LINK_BUDGET;
        let mut arena = risky_memory::SparsePages::new();
        arena.map(0, 4096, risky_core::Perm::RW).unwrap();
        let stop = f(&raw mut cpu, &raw mut arena);
        assert_eq!(stop, STOP_UNSUPPORTED);
        assert_eq!(cpu.xregs[10], 42);
        assert_eq!(arena.read_u64(128).unwrap(), 42);
        assert_eq!(cpu.pc, 0x1010);
        assert_eq!(cpu.instret, 4);
    }

    /// Regression: an IR frame larger than a signed byte must be allocated
    /// with `sub rsp, imm32` (48 81 ec ..), not the sign-extending imm8 form
    /// (48 83 ec 88). The latter decoded as `sub rsp, -120`, moving RSP up
    /// into the caller's frame and corrupting the host stack — a release-only
    /// crash that still left guest state correct (so it passed differential
    /// testing). Hit by rv64ui-p-or, whose constant-building blocks need a
    /// 136-byte frame.
    #[test]
    fn rsp_frame_above_signed_byte_uses_imm32() {
        fn sub(n: i32) -> Vec<u8> {
            let mut e = Emit::new();
            e.sub_rsp_imm(n);
            e.into_bytes()
        }
        fn add(n: i32) -> Vec<u8> {
            let mut e = Emit::new();
            e.add_rsp_imm(n);
            e.into_bytes()
        }

        let mut want_sub = vec![0x48u8, 0x81, 0xec];
        want_sub.extend_from_slice(&136i32.to_le_bytes());
        assert_eq!(sub(136), want_sub, "136-byte frame must use imm32 sub");

        let mut want_add = vec![0x48u8, 0x81, 0xc4];
        want_add.extend_from_slice(&200i32.to_le_bytes());
        assert_eq!(add(200), want_add, "200-byte frame must use imm32 add");

        // Frames that fit a signed byte keep the compact, correct imm8 form.
        assert_eq!(sub(24), vec![0x48, 0x83, 0xec, 24]);
        assert_eq!(sub(127), vec![0x48, 0x83, 0xec, 127]);
    }
}
