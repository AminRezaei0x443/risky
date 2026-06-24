//! x86_64 machine-code emission and baseline RV64I codegen.
//!
//! M11.2 brings up the integer/control-flow baseline for SysV x86_64
//! hosts. Memory, atomics, FP, and CSR helper parity lands in M11.3;
//! until then the compiler stops before those ops and the runtime takes
//! the existing interpreter fallback path.

use risky_core::decode::Instr;
use risky_core::{Cpu64, Predecoded};

/// JIT reached the end of a compiled block. `cpu.pc` points at the next
/// guest block to dispatch.
pub const STOP_NEXT_BLOCK: u64 = 0;
/// JIT stopped before an unsupported instruction. `cpu.pc` points at it.
pub const STOP_UNSUPPORTED: u64 = 1;
/// JIT memory helper fault. M11.2 does not emit memory helpers yet.
pub const STOP_FAULT: u64 = 2;

/// Recorded location of a block-linking literal-pool entry.
#[derive(Debug, Clone, Copy)]
pub struct LinkSite {
    /// Byte offset of the 8-byte pool entry within the native block.
    pub pool_offset: usize,
    /// Guest PC this pool entry should tail-call after the target block
    /// is compiled.
    pub target_pc: u64,
}

/// Initial block-link target. Reached via `jmp` after `cpu.pc` has
/// already been written by the source block.
#[unsafe(no_mangle)]
pub extern "C" fn jit_exit_to_runtime(
    _cpu: *mut Cpu64,
    _arena: *mut risky_memory::ContigArena,
) -> u64 {
    STOP_NEXT_BLOCK
}

/// Memory backend the JIT is compiling for.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BackendKind {
    /// Single contiguous arena. M11.2 supports this for integer blocks.
    ContigArena,
    /// Sparse page-table backend. x86_64 support lands in M11.3.
    SparsePages,
}

/// Result of compiling one guest block.
#[derive(Debug)]
pub struct CompiledBlock {
    /// Guest start PC.
    pub start_pc: u64,
    /// Guest PC immediately after the scanned block.
    pub end_pc: u64,
    /// Raw x86_64 machine code.
    pub bytes: Vec<u8>,
    /// Retired RISC-V instruction count covered by this block.
    pub instr_count: u32,
    /// Patchable direct-link exits.
    pub link_sites: Vec<LinkSite>,
}

const MAX_BLOCK_INSTS: u32 = 256;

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

/// Compile a basic block targeting [`BackendKind::ContigArena`].
pub fn compile_block(predecoded: &Predecoded, start_pc: u64) -> Option<CompiledBlock> {
    compile_block_for(predecoded, start_pc, BackendKind::ContigArena)
}

/// Compile a basic block starting at `start_pc`.
pub fn compile_block_for(
    predecoded: &Predecoded,
    start_pc: u64,
    backend: BackendKind,
) -> Option<CompiledBlock> {
    if backend != BackendKind::ContigArena {
        return None;
    }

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

    let mut e = Emit::new();
    let mut link_sites = Vec::new();
    let mut cur_retired = 0u32;
    for (instr, op_pc, length) in &ops {
        let delta = if *length == 8 { 2 } else { 1 };
        cur_retired += delta;
        emit_instr(&mut e, &mut link_sites, *instr, *op_pc, *length, cur_retired);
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

    let final_link_sites = finish_link_sites(&mut e, link_sites);
    Some(CompiledBlock {
        start_pc,
        end_pc: pc,
        bytes: e.into_bytes(),
        instr_count: retired,
        link_sites: final_link_sites,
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
    use Instr::*;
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
        | Mul { .. } | Mulw { .. } => EmitClass::Straight,
        Beq { .. } | Bne { .. } | Blt { .. } | Bge { .. } | Bltu { .. } | Bgeu { .. }
        | Jal { .. } | Jalr { .. } | FusedAuipcJalr { .. } => EmitClass::Terminator,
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
) {
    use Instr::*;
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
            emit_linked_exit(e, link_sites, pc.wrapping_add(imm as u64));
        }
        FusedAuipcJalr { rd, imm } => {
            let target = pc.wrapping_add(imm as u64) & !1;
            write_xreg_imm(e, rd, pc.wrapping_add(length));
            emit_set_pc_imm(e, target);
            emit_bump_instret(e, retired);
            emit_linked_exit(e, link_sites, target);
        }
        Jalr { rd, rs1, imm } => {
            load_xreg(e, Reg64::Rdx, rs1);
            e.add_ri32(Reg64::Rdx, imm as i32);
            e.and_ri32(Reg64::Rdx, -2);
            write_xreg_imm(e, rd, pc.wrapping_add(length));
            e.mov_mr64(Reg64::Rdi, pc_off(), Reg64::Rdx);
            emit_bump_instret(e, retired);
            emit_return(e, STOP_NEXT_BLOCK);
        }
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
    emit_linked_exit(e, link_sites, pc.wrapping_add(length));
    let taken_label = e.len();
    e.patch_rel32(taken_jcc, taken_label);
    let target = pc.wrapping_add(imm as u64);
    emit_set_pc_imm(e, target);
    emit_linked_exit(e, link_sites, target);
}

fn emit_set_pc_imm(e: &mut Emit, pc: u64) {
    e.mov_ri64(Reg64::Rax, pc);
    e.mov_mr64(Reg64::Rdi, pc_off(), Reg64::Rax);
}

fn emit_bump_instret(e: &mut Emit, amount: u32) {
    if amount != 0 {
        e.add_m64_imm32(Reg64::Rdi, instret_off(), amount as i32);
    }
}

fn emit_return(e: &mut Emit, code: u64) {
    e.mov_ri64(Reg64::Rax, code);
    e.ret();
}

fn emit_linked_exit(e: &mut Emit, link_sites: &mut Vec<PendingLinkSite>, target_pc: u64) {
    e.mov_rm64(Reg64::Rax, Reg64::Rdi, jit_link_budget_off());
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_before = e.jcc_rel32(XCond::E);
    e.sub_ri32(Reg64::Rax, 1);
    e.mov_mr64(Reg64::Rdi, jit_link_budget_off(), Reg64::Rax);
    e.test_rr64(Reg64::Rax, Reg64::Rax);
    let zero_after = e.jcc_rel32(XCond::E);
    let disp_off = e.mov_rax_rip_disp32(0);
    e.jmp_rax();
    let runtime_exit = e.len();
    e.patch_rel32(zero_before, runtime_exit);
    e.patch_rel32(zero_after, runtime_exit);
    emit_return(e, STOP_NEXT_BLOCK);
    link_sites.push(PendingLinkSite { disp_off, target_pc });
}

fn finish_link_sites(e: &mut Emit, pending: Vec<PendingLinkSite>) -> Vec<LinkSite> {
    e.align_to(8);
    pending
        .into_iter()
        .map(|site| {
            let pool_offset = e.len();
            e.raw_u64(jit_exit_to_runtime as *const () as usize as u64);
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

struct PendingLinkSite {
    disp_off: usize,
    target_pc: u64,
}

fn load_xreg(e: &mut Emit, dst: Reg64, idx: u8) {
    if idx == 0 {
        e.xor_rr64(dst, dst);
    } else {
        e.mov_rm64(dst, Reg64::Rdi, xreg_off(idx));
    }
}

fn store_xreg(e: &mut Emit, idx: u8, src: Reg64) {
    if idx != 0 {
        e.mov_mr64(Reg64::Rdi, xreg_off(idx), src);
    }
}

fn write_xreg_imm(e: &mut Emit, idx: u8, value: u64) {
    if idx != 0 {
        e.mov_ri64(Reg64::Rax, value);
        store_xreg(e, idx, Reg64::Rax);
    }
}

/// Integer 64-bit register in x86_64 encoding order.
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

/// Byte emitter for a single x86_64 code buffer.
#[derive(Clone, Debug, Default)]
pub struct Emit {
    bytes: Vec<u8>,
}

impl Emit {
    /// Start an empty emitter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    /// Emit `mov dst32, src32`.
    pub fn mov_rr32(&mut self, dst: Reg64, src: Reg64) {
        self.rex(false, src.high(), false, dst.high());
        self.bytes.push(0x89);
        self.modrm(0b11, src.low3(), dst.low3());
    }

    /// Emit `mov dst, [base + disp32]`.
    pub fn mov_rm64(&mut self, dst: Reg64, base: Reg64, disp: i32) {
        self.rex(true, dst.high(), false, base.high());
        self.bytes.push(0x8b);
        self.modrm(0b10, dst.low3(), base.low3());
        self.bytes.extend_from_slice(&disp.to_le_bytes());
    }

    /// Emit `mov [base + disp32], src`.
    pub fn mov_mr64(&mut self, base: Reg64, disp: i32, src: Reg64) {
        self.rex(true, src.high(), false, base.high());
        self.bytes.push(0x89);
        self.modrm(0b10, src.low3(), base.low3());
        self.bytes.extend_from_slice(&disp.to_le_bytes());
    }

    /// Emit `mov rax, [rip + disp32]`. Returns the displacement offset.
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

    fn add_m64_imm32(&mut self, base: Reg64, disp: i32, imm: i32) {
        self.rex(true, false, false, base.high());
        self.bytes.push(0x81);
        self.modrm(0b10, 0, base.low3());
        self.bytes.extend_from_slice(&disp.to_le_bytes());
        self.bytes.extend_from_slice(&imm.to_le_bytes());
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

    fn jmp_rax(&mut self) {
        self.bytes.extend_from_slice(&[0xff, 0xe0]);
    }

    fn raw_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn align_to(&mut self, align: usize) {
        while self.bytes.len() % align != 0 {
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
    use super::{compile_block, Emit, Reg64, STOP_UNSUPPORTED};
    use crate::ExecMem;
    use risky_core::{Cpu64, Predecoded, PredecodedRegion};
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
}
