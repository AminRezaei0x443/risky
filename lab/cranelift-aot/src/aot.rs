//! Cranelift AOT experiment — whole-program static translation of a
//! fully-translatable RV64 compute kernel.
//!
//! Unlike the shipped per-block JIT tier (one Cranelift function per basic
//! block, terminating exits, compiled lazily), this translates the ENTIRE
//! guest into a single Cranelift function, with all 32 integer registers
//! held as SSA `Variable`s. That gives Cranelift the wide compilation unit
//! it needs: guest registers stay in host registers across the whole loop,
//! and its optimizer + register allocator see the full CFG.
//!
//! Two emission backends are measured:
//!   * `cranelift-jit`    — finalize in-process, get a callable pointer.
//!   * `cranelift-object` — emit a native `.o`, link to a `.so`, dlopen.
//!
//! Usage: `aot <kernel.elf> [--object]`
//!
//! The compiled function has signature
//!   `extern "C" fn(regs: *mut i64, ram: *mut u8) -> i64`
//! returning the retired guest-instruction count; final register state is
//! flushed back through `regs`.

use std::collections::BTreeMap;
use std::time::Instant;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, AbiParam, Block as ClifBlock, BlockCall, InstBuilder, JumpTableData, MemFlags, TrapCode,
    Value,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{isa, Context};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use target_lexicon::Triple;

use risky_core::{decode, Instr};
use risky_elf::Elf64;

const RAM_SIZE: usize = 64 << 20; // 64 MiB flat guest RAM
const CAGE_GUARD: usize = 64 << 10;

#[cfg(target_os = "linux")]
struct Cage {
    mapping: *mut libc::c_void,
    mapping_len: usize,
    ram: *mut u8,
}

#[cfg(target_os = "linux")]
impl Cage {
    fn new() -> Self {
        let mapping_len = RAM_SIZE + 2 * CAGE_GUARD;
        // SAFETY: anonymous private reservation; checked against MAP_FAILED
        // before the middle span is made writable.
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                mapping_len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED, "reserve VM cage");
        // SAFETY: CAGE_GUARD lies inside the reservation and both sizes are
        // page-aligned constants.
        let ram = unsafe { mapping.cast::<u8>().add(CAGE_GUARD) };
        let result =
            unsafe { libc::mprotect(ram.cast(), RAM_SIZE, libc::PROT_READ | libc::PROT_WRITE) };
        assert_eq!(result, 0, "map cage payload");
        Self {
            mapping,
            mapping_len,
            ram,
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Cage {
    fn drop(&mut self) {
        // SAFETY: exact mapping returned by mmap, still owned by self.
        unsafe {
            libc::munmap(self.mapping, self.mapping_len);
        }
    }
}

// ---------------------------------------------------------------------------
// ELF text access
// ---------------------------------------------------------------------------

/// Loadable segments, address-indexed, so we can read instruction words at
/// any guest PC.
struct Image {
    segs: Vec<(u64, Vec<u8>)>, // (vaddr, bytes)
    entry: u64,
}

impl Image {
    fn load(bytes: &[u8]) -> Image {
        let elf = Elf64::parse(bytes).expect("parse ELF");
        let mut segs = Vec::new();
        for ph in elf.program_headers().expect("phdrs") {
            if ph.p_type == 1 && ph.p_memsz > 0 {
                let off = ph.p_offset as usize;
                let fsz = ph.p_filesz as usize;
                let mut data = vec![0u8; ph.p_memsz as usize];
                data[..fsz].copy_from_slice(&bytes[off..off + fsz]);
                segs.push((ph.p_vaddr, data));
            }
        }
        Image { segs, entry: elf.e_entry }
    }

    fn byte(&self, addr: u64) -> u8 {
        for (base, data) in &self.segs {
            if addr >= *base && addr < *base + data.len() as u64 {
                return data[(addr - *base) as usize];
            }
        }
        panic!("pc {addr:#x} not in any loadable segment");
    }
    fn u16(&self, addr: u64) -> u16 {
        u16::from_le_bytes([self.byte(addr), self.byte(addr + 1)])
    }
    fn u32(&self, addr: u64) -> u32 {
        u32::from_le_bytes([
            self.byte(addr),
            self.byte(addr + 1),
            self.byte(addr + 2),
            self.byte(addr + 3),
        ])
    }

    /// Decode one instruction at `pc`; return (instr, byte length).
    fn decode_at(&self, pc: u64) -> (Instr, u64) {
        let lo = self.u16(pc);
        if lo & 0b11 != 0b11 {
            (decode(risky_core::rvc::decompress(lo)), 2)
        } else {
            (decode(self.u32(pc)), 4)
        }
    }
}

// ---------------------------------------------------------------------------
// Block discovery (leaders + cutting)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Term {
    Fallthrough { next: u64 },
    Branch { cc: IntCC, rs1: u8, rs2: u8, taken: u64, fall: u64 },
    Jump { target: u64, link_reg: u8, link_pc: u64 },
    Indirect { rs1: u8, imm: i64, link_reg: u8, link_pc: u64 },
    Ecall,
}

struct GBlock {
    body: Vec<(u64, Instr)>, // non-terminator instrs (pc, instr)
    instr_count: u32,
    term: Term,
}

fn branch_cc(i: &Instr) -> Option<IntCC> {
    Some(match i {
        Instr::Beq { .. } => IntCC::Equal,
        Instr::Bne { .. } => IntCC::NotEqual,
        Instr::Blt { .. } => IntCC::SignedLessThan,
        Instr::Bge { .. } => IntCC::SignedGreaterThanOrEqual,
        Instr::Bltu { .. } => IntCC::UnsignedLessThan,
        Instr::Bgeu { .. } => IntCC::UnsignedGreaterThanOrEqual,
        _ => return None,
    })
}

/// Successors of a terminator instruction at `pc` (len = its byte length),
/// or `None` if `i` is not a terminator. A call (`jal`/`jalr` with a link
/// register) also makes its return site — the fall-through — a leader,
/// since control returns there via the callee's `ret`.
fn term_successors(i: &Instr, pc: u64, len: u64) -> Option<Vec<u64>> {
    let next = pc + len;
    Some(match i {
        Instr::Beq { imm, .. }
        | Instr::Bne { imm, .. }
        | Instr::Blt { imm, .. }
        | Instr::Bge { imm, .. }
        | Instr::Bltu { imm, .. }
        | Instr::Bgeu { imm, .. } => vec![pc.wrapping_add(*imm as u64), next],
        Instr::Jal { rd, imm } => {
            if *rd != 0 {
                vec![pc.wrapping_add(*imm as u64), next] // call: target + return site
            } else {
                vec![pc.wrapping_add(*imm as u64)] // plain jump
            }
        }
        // Indirect: target is dynamic (resolved at runtime via the dispatch
        // table). A linked jalr (indirect call) still returns to `next`.
        Instr::Jalr { rd, .. } => {
            if *rd != 0 {
                vec![next]
            } else {
                vec![]
            }
        }
        Instr::Ecall | Instr::Ebreak => vec![],
        _ => return None,
    })
}

/// Two-phase CFG recovery: discover all block leaders following static
/// control flow, then cut maximal blocks between leaders.
fn discover(img: &Image) -> BTreeMap<u64, GBlock> {
    // Phase A: leaders.
    let mut leaders = std::collections::BTreeSet::new();
    leaders.insert(img.entry);
    let mut work = vec![img.entry];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(start) = work.pop() {
        if !seen.insert(start) {
            continue;
        }
        let mut pc = start;
        loop {
            let (i, len) = img.decode_at(pc);
            if let Some(succs) = term_successors(&i, pc, len) {
                for s in &succs {
                    leaders.insert(*s);
                    work.push(*s);
                }
                break;
            }
            pc += len;
        }
    }

    // Phase B: cut blocks [leader .. next leader | terminator].
    let mut blocks = BTreeMap::new();
    for &start in &leaders {
        let mut pc = start;
        let mut body = Vec::new();
        let mut count = 0u32;
        let term = loop {
            let (i, len) = img.decode_at(pc);
            if let Some(cc) = branch_cc(&i) {
                let (rs1, rs2, imm) = branch_fields(&i);
                count += 1;
                break Term::Branch {
                    cc,
                    rs1,
                    rs2,
                    taken: pc.wrapping_add(imm as u64),
                    fall: pc + len,
                };
            }
            match i {
                Instr::Jal { rd, imm } => {
                    count += 1;
                    break Term::Jump {
                        target: pc.wrapping_add(imm as u64),
                        link_reg: rd,
                        link_pc: pc + len,
                    };
                }
                Instr::Jalr { rd, rs1, imm } => {
                    count += 1;
                    break Term::Indirect { rs1, imm, link_reg: rd, link_pc: pc + len };
                }
                Instr::Ecall | Instr::Ebreak => {
                    count += 1;
                    break Term::Ecall;
                }
                _ => {}
            }
            // Non-terminator: stop if the *next* pc is another leader.
            body.push((pc, i));
            count += 1;
            let npc = pc + len;
            if leaders.contains(&npc) {
                break Term::Fallthrough { next: npc };
            }
            pc = npc;
        };
        blocks.insert(start, GBlock { body, instr_count: count, term });
    }
    blocks
}

fn branch_fields(i: &Instr) -> (u8, u8, i64) {
    match *i {
        Instr::Beq { rs1, rs2, imm }
        | Instr::Bne { rs1, rs2, imm }
        | Instr::Blt { rs1, rs2, imm }
        | Instr::Bge { rs1, rs2, imm }
        | Instr::Bltu { rs1, rs2, imm }
        | Instr::Bgeu { rs1, rs2, imm } => (rs1, rs2, imm),
        _ => unreachable!(),
    }
}

// ---------------------------------------------------------------------------
// CLIF construction
// ---------------------------------------------------------------------------

struct Tr<'a> {
    b: FunctionBuilder<'a>,
    xr: [Variable; 32],
    instret: Variable,
    ram: Variable,
    regs: Variable,
    guard_memory: bool,
}

impl Tr<'_> {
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
    fn safe_div(&mut self, a: Value, d: Value, signed: bool) -> Value {
        let zero = self.b.ins().iconst(types::I64, 0);
        let one = self.b.ins().iconst(types::I64, 1);
        let is_zero = self.b.ins().icmp(IntCC::Equal, d, zero);
        if signed {
            let (is_ov, safe_d) = self.ov_guard(a, d, is_zero, one);
            let raw = self.b.ins().sdiv(a, safe_d);
            let neg1 = self.b.ins().iconst(types::I64, -1);
            let r = self.b.ins().select(is_zero, neg1, raw);
            self.b.ins().select(is_ov, a, r)
        } else {
            let safe_d = self.b.ins().select(is_zero, one, d);
            let raw = self.b.ins().udiv(a, safe_d);
            let allones = self.b.ins().iconst(types::I64, -1);
            self.b.ins().select(is_zero, allones, raw)
        }
    }
    fn safe_rem(&mut self, a: Value, d: Value, signed: bool) -> Value {
        let zero = self.b.ins().iconst(types::I64, 0);
        let one = self.b.ins().iconst(types::I64, 1);
        let is_zero = self.b.ins().icmp(IntCC::Equal, d, zero);
        if signed {
            let (is_ov, safe_d) = self.ov_guard(a, d, is_zero, one);
            let raw = self.b.ins().srem(a, safe_d);
            let r = self.b.ins().select(is_zero, a, raw);
            self.b.ins().select(is_ov, zero, r)
        } else {
            let safe_d = self.b.ins().select(is_zero, one, d);
            let raw = self.b.ins().urem(a, safe_d);
            self.b.ins().select(is_zero, a, raw)
        }
    }
    fn ov_guard(&mut self, a: Value, d: Value, is_zero: Value, one: Value) -> (Value, Value) {
        let imin = self.b.ins().iconst(types::I64, i64::MIN);
        let neg1 = self.b.ins().iconst(types::I64, -1);
        let a_min = self.b.ins().icmp(IntCC::Equal, a, imin);
        let d_neg1 = self.b.ins().icmp(IntCC::Equal, d, neg1);
        let is_ov = self.b.ins().band(a_min, d_neg1);
        let bad = self.b.ins().bor(is_zero, is_ov);
        let safe_d = self.b.ins().select(bad, one, d);
        (is_ov, safe_d)
    }

    /// Host pointer for a guest load/store: ram_base + (rs1 + imm).
    ///
    /// `--guarded` adds a non-wrapping flat-RAM bounds check. It still does
    /// not model page permissions or CoW, but separates register-allocation
    /// gains from the largest missing sandbox cost.
    fn addr(&mut self, rs1: u8, imm: i64, width: u64) -> Value {
        let base = self.rd(rs1);
        let a = self.b.ins().iadd_imm(base, imm);
        if self.guard_memory {
            let last_start = RAM_SIZE as u64 - width;
            let in_bounds =
                self.b.ins().icmp_imm(IntCC::UnsignedLessThanOrEqual, a, last_start as i64);
            self.b.ins().trapz(in_bounds, TrapCode::unwrap_user(1));
        }
        let ram = self.b.use_var(self.ram);
        self.b.ins().iadd(ram, a)
    }

    fn straight(&mut self, i: Instr, pc: u64) {
        match i {
            Instr::Lui { rd, imm } => { let v = self.b.ins().iconst(types::I64, imm); self.wr(rd, v); }
            Instr::Auipc { rd, imm } => { let v = self.b.ins().iconst(types::I64, pc.wrapping_add(imm as u64) as i64); self.wr(rd, v); }
            Instr::Addi { rd, rs1, imm } => { let a = self.rd(rs1); let v = self.b.ins().iadd_imm(a, imm); self.wr(rd, v); }
            Instr::Addiw { rd, rs1, imm } => { let a = self.rd(rs1); let s = self.b.ins().iadd_imm(a, imm); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Andi { rd, rs1, imm } => { let a = self.rd(rs1); let v = self.b.ins().band_imm(a, imm); self.wr(rd, v); }
            Instr::Ori { rd, rs1, imm } => { let a = self.rd(rs1); let v = self.b.ins().bor_imm(a, imm); self.wr(rd, v); }
            Instr::Xori { rd, rs1, imm } => { let a = self.rd(rs1); let v = self.b.ins().bxor_imm(a, imm); self.wr(rd, v); }
            Instr::Slti { rd, rs1, imm } => { let a = self.rd(rs1); let c = self.b.ins().icmp_imm(IntCC::SignedLessThan, a, imm); let v = self.b.ins().uextend(types::I64, c); self.wr(rd, v); }
            Instr::Sltiu { rd, rs1, imm } => { let a = self.rd(rs1); let c = self.b.ins().icmp_imm(IntCC::UnsignedLessThan, a, imm); let v = self.b.ins().uextend(types::I64, c); self.wr(rd, v); }
            Instr::Slli { rd, rs1, shamt } => { let a = self.rd(rs1); let v = self.b.ins().ishl_imm(a, shamt as i64); self.wr(rd, v); }
            Instr::Srli { rd, rs1, shamt } => { let a = self.rd(rs1); let v = self.b.ins().ushr_imm(a, shamt as i64); self.wr(rd, v); }
            Instr::Srai { rd, rs1, shamt } => { let a = self.rd(rs1); let v = self.b.ins().sshr_imm(a, shamt as i64); self.wr(rd, v); }
            Instr::Slliw { rd, rs1, shamt } => { let a = self.rd(rs1); let s = self.b.ins().ishl_imm(a, (shamt & 31) as i64); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Srliw { rd, rs1, shamt } => { let a = self.rd(rs1); let a32 = self.b.ins().ireduce(types::I32, a); let lo = self.b.ins().uextend(types::I64, a32); let s = self.b.ins().ushr_imm(lo, (shamt & 31) as i64); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Sraiw { rd, rs1, shamt } => { let a = self.rd(rs1); let lo32 = self.b.ins().ireduce(types::I32, a); let r = self.b.ins().sshr_imm(lo32, (shamt & 31) as i64); let v = self.b.ins().sextend(types::I64, r); self.wr(rd, v); }
            Instr::Add { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().iadd(a, c); self.wr(rd, v); }
            Instr::Sub { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().isub(a, c); self.wr(rd, v); }
            Instr::And { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().band(a, c); self.wr(rd, v); }
            Instr::Or { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().bor(a, c); self.wr(rd, v); }
            Instr::Xor { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().bxor(a, c); self.wr(rd, v); }
            Instr::Sll { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().ishl(a, c); self.wr(rd, v); }
            Instr::Srl { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().ushr(a, c); self.wr(rd, v); }
            Instr::Sra { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().sshr(a, c); self.wr(rd, v); }
            Instr::Slt { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let cmp = self.b.ins().icmp(IntCC::SignedLessThan, a, c); let v = self.b.ins().uextend(types::I64, cmp); self.wr(rd, v); }
            Instr::Sltu { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let cmp = self.b.ins().icmp(IntCC::UnsignedLessThan, a, c); let v = self.b.ins().uextend(types::I64, cmp); self.wr(rd, v); }
            Instr::Addw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let s = self.b.ins().iadd(a, c); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Subw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let s = self.b.ins().isub(a, c); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Sllw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let m = self.b.ins().band_imm(c, 31); let s = self.b.ins().ishl(a, m); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Srlw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a32 = self.b.ins().ireduce(types::I32, a); let lo = self.b.ins().uextend(types::I64, a32); let m = self.b.ins().band_imm(c, 31); let s = self.b.ins().ushr(lo, m); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Sraw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let lo32 = self.b.ins().ireduce(types::I32, a); let bm = self.b.ins().band_imm(c, 31); let m32 = self.b.ins().ireduce(types::I32, bm); let r = self.b.ins().sshr(lo32, m32); let v = self.b.ins().sextend(types::I64, r); self.wr(rd, v); }
            Instr::Mul { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.b.ins().imul(a, c); self.wr(rd, v); }
            Instr::Mulw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let s = self.b.ins().imul(a, c); let v = self.sext_w(s); self.wr(rd, v); }
            Instr::Mulh { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a = self.b.ins().sextend(types::I128, a); let c = self.b.ins().sextend(types::I128, c); let p = self.b.ins().imul(a, c); let hi = self.b.ins().sshr_imm(p, 64); let v = self.b.ins().ireduce(types::I64, hi); self.wr(rd, v); }
            Instr::Mulhu { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a = self.b.ins().uextend(types::I128, a); let c = self.b.ins().uextend(types::I128, c); let p = self.b.ins().imul(a, c); let hi = self.b.ins().ushr_imm(p, 64); let v = self.b.ins().ireduce(types::I64, hi); self.wr(rd, v); }
            Instr::Mulhsu { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a = self.b.ins().sextend(types::I128, a); let c = self.b.ins().uextend(types::I128, c); let p = self.b.ins().imul(a, c); let hi = self.b.ins().sshr_imm(p, 64); let v = self.b.ins().ireduce(types::I64, hi); self.wr(rd, v); }
            Instr::Div { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.safe_div(a, c, true); self.wr(rd, v); }
            Instr::Divu { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.safe_div(a, c, false); self.wr(rd, v); }
            Instr::Rem { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.safe_rem(a, c, true); self.wr(rd, v); }
            Instr::Remu { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let v = self.safe_rem(a, c, false); self.wr(rd, v); }
            Instr::Divw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().sextend(types::I64, a32); let c32 = self.b.ins().ireduce(types::I32, c); let c = self.b.ins().sextend(types::I64, c32); let r = self.safe_div(a, c, true); let v = self.sext_w(r); self.wr(rd, v); }
            Instr::Divuw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().uextend(types::I64, a32); let c32 = self.b.ins().ireduce(types::I32, c); let c = self.b.ins().uextend(types::I64, c32); let r = self.safe_div(a, c, false); let v = self.sext_w(r); self.wr(rd, v); }
            Instr::Remw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().sextend(types::I64, a32); let c32 = self.b.ins().ireduce(types::I32, c); let c = self.b.ins().sextend(types::I64, c32); let r = self.safe_rem(a, c, true); let v = self.sext_w(r); self.wr(rd, v); }
            Instr::Remuw { rd, rs1, rs2 } => { let (a, c) = (self.rd(rs1), self.rd(rs2)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().uextend(types::I64, a32); let c32 = self.b.ins().ireduce(types::I32, c); let c = self.b.ins().uextend(types::I64, c32); let r = self.safe_rem(a, c, false); let v = self.sext_w(r); self.wr(rd, v); }
            Instr::Lb { rd, rs1, imm } => { let p = self.addr(rs1, imm, 1); let x = self.b.ins().load(types::I8, MemFlags::trusted(), p, 0); let v = self.b.ins().sextend(types::I64, x); self.wr(rd, v); }
            Instr::Lbu { rd, rs1, imm } => { let p = self.addr(rs1, imm, 1); let x = self.b.ins().load(types::I8, MemFlags::trusted(), p, 0); let v = self.b.ins().uextend(types::I64, x); self.wr(rd, v); }
            Instr::Lh { rd, rs1, imm } => { let p = self.addr(rs1, imm, 2); let x = self.b.ins().load(types::I16, MemFlags::trusted(), p, 0); let v = self.b.ins().sextend(types::I64, x); self.wr(rd, v); }
            Instr::Lhu { rd, rs1, imm } => { let p = self.addr(rs1, imm, 2); let x = self.b.ins().load(types::I16, MemFlags::trusted(), p, 0); let v = self.b.ins().uextend(types::I64, x); self.wr(rd, v); }
            Instr::Lw { rd, rs1, imm } => { let p = self.addr(rs1, imm, 4); let x = self.b.ins().load(types::I32, MemFlags::trusted(), p, 0); let v = self.b.ins().sextend(types::I64, x); self.wr(rd, v); }
            Instr::Lwu { rd, rs1, imm } => { let p = self.addr(rs1, imm, 4); let x = self.b.ins().load(types::I32, MemFlags::trusted(), p, 0); let v = self.b.ins().uextend(types::I64, x); self.wr(rd, v); }
            Instr::Ld { rd, rs1, imm } => { let p = self.addr(rs1, imm, 8); let v = self.b.ins().load(types::I64, MemFlags::trusted(), p, 0); self.wr(rd, v); }
            Instr::Sb { rs1, rs2, imm } => { let p = self.addr(rs1, imm, 1); let x = self.rd(rs2); let x8 = self.b.ins().ireduce(types::I8, x); self.b.ins().store(MemFlags::trusted(), x8, p, 0); }
            Instr::Sh { rs1, rs2, imm } => { let p = self.addr(rs1, imm, 2); let x = self.rd(rs2); let x16 = self.b.ins().ireduce(types::I16, x); self.b.ins().store(MemFlags::trusted(), x16, p, 0); }
            Instr::Sw { rs1, rs2, imm } => { let p = self.addr(rs1, imm, 4); let x = self.rd(rs2); let x32 = self.b.ins().ireduce(types::I32, x); self.b.ins().store(MemFlags::trusted(), x32, p, 0); }
            Instr::Sd { rs1, rs2, imm } => { let p = self.addr(rs1, imm, 8); let x = self.rd(rs2); self.b.ins().store(MemFlags::trusted(), x, p, 0); }
            Instr::Fence | Instr::FenceI => {}
            other => panic!("unsupported instruction in AOT lab: {other:?} @ {pc:#x}"),
        }
    }
}

/// Populate `ctx.func` with the whole-program translation. Returns nothing;
/// the function is left ready for `Module::define_function`.
fn build(ctx: &mut Context, fbctx: &mut FunctionBuilderContext, img: &Image, blocks: &BTreeMap<u64, GBlock>, ptr: types::Type, guard_memory: bool) {
    ctx.func.signature.params.push(AbiParam::new(ptr)); // regs
    ctx.func.signature.params.push(AbiParam::new(ptr)); // ram
    ctx.func.signature.returns.push(AbiParam::new(types::I64)); // retired

    let mut b = FunctionBuilder::new(&mut ctx.func, fbctx);

    // One CLIF block per guest block, plus a preamble entry block.
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    let mut cb: BTreeMap<u64, ClifBlock> = BTreeMap::new();
    for &pc in blocks.keys() {
        cb.insert(pc, b.create_block());
    }

    // Indirect-jump support (jalr/ret): a dispatch block resolves a runtime
    // target PC through a jump table over every discovered block leader.
    // Non-leader slots and out-of-range PCs fall to a trap block that
    // flushes state and returns -1 (honest "untranslated target" failure).
    let has_indirect = blocks.values().any(|k| matches!(k.term, Term::Indirect { .. }));
    let min_pc = *blocks.keys().next().unwrap();
    let max_pc = *blocks.keys().next_back().unwrap();
    let nslots = ((max_pc - min_pc) >> 1) as usize + 1;
    let (dispatch_blk, disp2_blk, trap_blk, jt) = if has_indirect {
        let d = b.create_block();
        let d2 = b.create_block();
        let tr = b.create_block();
        let trap_call = BlockCall::new(tr, &[], &mut b.func.dfg.value_lists);
        let mut calls = Vec::with_capacity(nslots);
        for i in 0..nslots {
            let pc = min_pc + (i as u64) * 2;
            calls.push(match cb.get(&pc) {
                Some(&blk) => BlockCall::new(blk, &[], &mut b.func.dfg.value_lists),
                None => trap_call,
            });
        }
        let jt = b.func.create_jump_table(JumpTableData::new(trap_call, &calls));
        (Some(d), Some(d2), Some(tr), Some(jt))
    } else {
        (None, None, None, None)
    };

    // Declare variables: 32 xregs + instret + ram + regs pointers + the
    // indirect-dispatch target pc.
    let xr: [Variable; 32] = std::array::from_fn(|i| Variable::from_u32(i as u32));
    let instret = Variable::from_u32(32);
    let ram = Variable::from_u32(33);
    let regs = Variable::from_u32(34);
    let disp_pc = Variable::from_u32(35);
    for v in xr.iter() {
        b.declare_var(*v, types::I64);
    }
    b.declare_var(instret, types::I64);
    b.declare_var(ram, ptr);
    b.declare_var(regs, ptr);
    b.declare_var(disp_pc, types::I64);

    // Preamble: load initial registers from `regs`, zero instret, jump in.
    b.switch_to_block(entry);
    let regs_ptr = b.block_params(entry)[0];
    let ram_ptr = b.block_params(entry)[1];
    b.def_var(regs, regs_ptr);
    b.def_var(ram, ram_ptr);
    for r in 1..32u8 {
        let v = b.ins().load(types::I64, MemFlags::trusted(), regs_ptr, i32::from(r) * 8);
        b.def_var(xr[r as usize], v);
    }
    let zero = b.ins().iconst(types::I64, 0);
    b.def_var(instret, zero);
    b.ins().jump(cb[&img.entry], &[]);

    let mut t = Tr { b, xr, instret, ram, regs, guard_memory };

    for (pc, blk) in blocks {
        t.b.switch_to_block(cb[pc]);
        // Retire this block's instruction count up-front.
        let cur = t.b.use_var(t.instret);
        let bumped = t.b.ins().iadd_imm(cur, i64::from(blk.instr_count));
        t.b.def_var(t.instret, bumped);

        for &(ipc, instr) in &blk.body {
            t.straight(instr, ipc);
        }
        match blk.term {
            Term::Fallthrough { next } => {
                t.b.ins().jump(cb[&next], &[]);
            }
            Term::Branch { cc, rs1, rs2, taken, fall } => {
                let l = t.rd(rs1);
                let r = t.rd(rs2);
                let c = t.b.ins().icmp(cc, l, r);
                t.b.ins().brif(c, cb[&taken], &[], cb[&fall], &[]);
            }
            Term::Jump { target, link_reg, link_pc } => {
                if link_reg != 0 {
                    let v = t.b.ins().iconst(types::I64, link_pc as i64);
                    t.wr(link_reg, v);
                }
                t.b.ins().jump(cb[&target], &[]);
            }
            Term::Indirect { rs1, imm, link_reg, link_pc } => {
                // jalr: compute the target BEFORE writing the link register
                // (rs1 may equal link_reg), clear bit 0 per the spec, then
                // resolve through the dispatch table.
                let base = t.rd(rs1);
                let tgt = t.b.ins().iadd_imm(base, imm);
                let tgt = t.b.ins().band_imm(tgt, -2);
                if link_reg != 0 {
                    let v = t.b.ins().iconst(types::I64, link_pc as i64);
                    t.wr(link_reg, v);
                }
                t.b.def_var(disp_pc, tgt);
                t.b.ins().jump(dispatch_blk.expect("indirect implies dispatch"), &[]);
            }
            Term::Ecall => {
                // Flush registers back to the `regs` array and return the
                // retired count.
                let regs_ptr = t.b.use_var(t.regs);
                for r in 1..32u8 {
                    let v = t.b.use_var(t.xr[r as usize]);
                    t.b.ins().store(MemFlags::trusted(), v, regs_ptr, i32::from(r) * 8);
                }
                let ret = t.b.use_var(t.instret);
                t.b.ins().return_(&[ret]);
            }
        }
    }

    // Emit the dispatch machinery: bounds-check the target in 64-bit space
    // (so the 32-bit table index can't alias after truncation), then
    // br_table into the leader's block; unknown targets flush and return -1.
    if let (Some(d), Some(d2), Some(tr), Some(jt)) = (dispatch_blk, disp2_blk, trap_blk, jt) {
        t.b.switch_to_block(d);
        let pcv = t.b.use_var(disp_pc);
        let off = t.b.ins().iadd_imm(pcv, -(min_pc as i64));
        let idx = t.b.ins().ushr_imm(off, 1);
        let inb = t.b.ins().icmp_imm(IntCC::UnsignedLessThan, idx, nslots as i64);
        t.b.ins().brif(inb, d2, &[], tr, &[]);

        t.b.switch_to_block(d2);
        let idx32 = t.b.ins().ireduce(types::I32, idx);
        t.b.ins().br_table(idx32, jt);

        t.b.switch_to_block(tr);
        let regs_ptr = t.b.use_var(t.regs);
        for r in 1..32u8 {
            let v = t.b.use_var(t.xr[r as usize]);
            t.b.ins().store(MemFlags::trusted(), v, regs_ptr, i32::from(r) * 8);
        }
        // Faulting pc goes in the x0 slot for diagnostics.
        let pv = t.b.use_var(disp_pc);
        t.b.ins().store(MemFlags::trusted(), pv, regs_ptr, 0);
        let m1 = t.b.ins().iconst(types::I64, -1);
        t.b.ins().return_(&[m1]);

        t.b.seal_block(d);
        t.b.seal_block(d2);
        t.b.seal_block(tr);
    }

    t.b.seal_block(entry);
    for &pc in blocks.keys() {
        t.b.seal_block(cb[&pc]);
    }
    t.b.finalize();
}

// ---------------------------------------------------------------------------
// ISA + backends
// ---------------------------------------------------------------------------

fn host_isa() -> isa::OwnedTargetIsa {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").unwrap();
    isa::lookup(Triple::host()).unwrap().finish(settings::Flags::new(flags)).unwrap()
}

/// Run the compiled function; returns (retired, final a0, wall_ms). Guest
/// memory is a flat buffer with loadable segments copied in at their vaddrs
/// (so .rodata/.data/.bss work), and the stack pointer near the top.
fn run(
    f: extern "C" fn(*mut i64, *mut u8) -> i64,
    img: &Image,
    cage_memory: bool,
) -> (i64, i64, f64) {
    let mut vec_ram = (!cage_memory).then(|| vec![0u8; RAM_SIZE]);
    #[cfg(target_os = "linux")]
    let cage = cage_memory.then(Cage::new);
    #[cfg(not(target_os = "linux"))]
    assert!(!cage_memory, "--cage requires Linux mmap");
    #[cfg(target_os = "linux")]
    let ram_ptr = cage
        .as_ref()
        .map_or_else(|| vec_ram.as_mut().unwrap().as_mut_ptr(), |cage| cage.ram);
    #[cfg(not(target_os = "linux"))]
    let ram_ptr = vec_ram.as_mut().unwrap().as_mut_ptr();
    for (base, data) in &img.segs {
        let b = *base as usize;
        assert!(b + data.len() <= RAM_SIZE);
        // SAFETY: the segment range was checked against RAM_SIZE and both
        // backing modes expose RAM_SIZE writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ram_ptr.add(b), data.len());
        }
    }
    let mut regs = [0i64; 32];
    regs[2] = (RAM_SIZE as i64) - 64; // sp near top of RAM, 16-aligned-ish
    let t0 = Instant::now();
    let retired = f(regs.as_mut_ptr(), ram_ptr);
    let wall = t0.elapsed().as_secs_f64() * 1e3;
    (retired, regs[10], wall)
}

fn run_jit(
    img: &Image,
    blocks: &BTreeMap<u64, GBlock>,
    guard_memory: bool,
    cage_memory: bool,
) {
    let isa = host_isa();
    let ptr = isa.pointer_type();
    let builder = JITBuilder::with_isa(isa, default_libcall_names());
    let mut module = JITModule::new(builder);
    let mut ctx = module.make_context();
    let mut fbctx = FunctionBuilderContext::new();

    let t0 = Instant::now();
    build(&mut ctx, &mut fbctx, img, blocks, ptr, guard_memory);
    let id = module
        .declare_function("guest_main", Linkage::Export, &ctx.func.signature)
        .unwrap();
    module.define_function(id, &mut ctx).unwrap();
    module.clear_context(&mut ctx);
    module.finalize_definitions().unwrap();
    let compile_ms = t0.elapsed().as_secs_f64() * 1e3;
    let code = module.get_finalized_function(id);
    let code_len = ctx_code_len(&module, id); // best-effort; see note

    let f: extern "C" fn(*mut i64, *mut u8) -> i64 = unsafe { std::mem::transmute(code) };
    let (retired, a0, wall) = run(f, img, cage_memory);
    let mips = (retired as f64 / (wall / 1e3)) / 1e6;
    println!(
        "RESULT backend={} blocks={} compile_ms={:.2} code_bytes={} run_ms={:.1} retired={} mips={:.1} a0={}",
        if cage_memory {
            "jit-cage"
        } else if guard_memory {
            "jit-guarded"
        } else {
            "jit"
        },
        blocks.len(), compile_ms, code_len, wall, retired, mips, a0
    );
}

// The JITModule doesn't expose per-function code length cheaply across
// versions; report 0 when unavailable (object mode measures artifact size).
fn ctx_code_len(_m: &JITModule, _id: cranelift_module::FuncId) -> usize {
    0
}

fn run_object(
    img: &Image,
    blocks: &BTreeMap<u64, GBlock>,
    guard_memory: bool,
    cage_memory: bool,
) {
    let isa = host_isa();
    let ptr = isa.pointer_type();
    let obj = ObjectBuilder::new(isa, "guest", default_libcall_names()).unwrap();
    let mut module = ObjectModule::new(obj);
    let mut ctx = module.make_context();
    let mut fbctx = FunctionBuilderContext::new();

    let t0 = Instant::now();
    build(&mut ctx, &mut fbctx, img, blocks, ptr, guard_memory);
    let id = module
        .declare_function("guest_main", Linkage::Export, &ctx.func.signature)
        .unwrap();
    module.define_function(id, &mut ctx).unwrap();
    module.clear_context(&mut ctx);
    let product = module.finish();
    let bytes = product.emit().unwrap();
    let codegen_ms = t0.elapsed().as_secs_f64() * 1e3;
    let _ = id;

    let dir = std::env::temp_dir();
    let opath = dir.join("cranelift_aot_guest.o");
    let sopath = dir.join("cranelift_aot_guest.so");
    std::fs::write(&opath, &bytes).unwrap();

    let tl = Instant::now();
    let status = std::process::Command::new("cc")
        .args(["-shared", "-o"])
        .arg(&sopath)
        .arg(&opath)
        .status()
        .expect("run cc");
    assert!(status.success(), "cc link failed");
    let link_ms = tl.elapsed().as_secs_f64() * 1e3;

    let (retired, a0, wall) = unsafe {
        let lib = libloading::Library::new(&sopath).unwrap();
        let f: libloading::Symbol<extern "C" fn(*mut i64, *mut u8) -> i64> =
            lib.get(b"guest_main").unwrap();
        let raw: extern "C" fn(*mut i64, *mut u8) -> i64 = *f;
        run(raw, img, cage_memory)
    };
    let mips = (retired as f64 / (wall / 1e3)) / 1e6;
    println!(
        "RESULT backend=object blocks={} codegen_ms={:.2} obj_bytes={} link_ms={:.1} run_ms={:.1} retired={} mips={:.1} a0={}",
        blocks.len(), codegen_ms, bytes.len(), link_ms, wall, retired, mips, a0
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: aot <kernel.elf> [--object] [--guarded|--cage]");
        std::process::exit(2);
    }
    let bytes = std::fs::read(&args[1]).expect("read elf");
    let img = Image::load(&bytes);
    let blocks = discover(&img);
    let guarded = args.iter().any(|a| a == "--guarded");
    let cage = args.iter().any(|a| a == "--cage");
    assert!(!(guarded && cage), "choose software guard or VM cage");
    if args.iter().any(|a| a == "--object") {
        run_object(&img, &blocks, guarded, cage);
    } else {
        run_jit(&img, &blocks, guarded, cage);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod cage_tests {
    use super::*;

    #[test]
    fn cage_payload_is_writable() {
        let cage = Cage::new();
        // SAFETY: both bytes are inside the RW payload.
        unsafe {
            cage.ram.write_volatile(0x5a);
            cage.ram.add(RAM_SIZE - 1).write_volatile(0xa5);
            assert_eq!(cage.ram.read_volatile(), 0x5a);
            assert_eq!(cage.ram.add(RAM_SIZE - 1).read_volatile(), 0xa5);
        }
    }

    #[test]
    fn cage_guard_page_delivers_sigsegv() {
        let cage = Cage::new();
        // SAFETY: fork is used before any threads are created by this test.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork");
        if child == 0 {
            // SAFETY: deliberately touch the first PROT_NONE byte after the
            // payload. The child must die before returning.
            unsafe {
                cage.ram.add(RAM_SIZE).write_volatile(1);
                libc::_exit(0);
            }
        }
        let mut status = 0;
        // SAFETY: child is the live pid returned above; status is writable.
        assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
        assert!(libc::WIFSIGNALED(status), "status={status:#x}");
        assert_eq!(libc::WTERMSIG(status), libc::SIGSEGV);
    }
}
