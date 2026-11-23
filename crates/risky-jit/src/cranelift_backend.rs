//! Experimental single-block compilation through Cranelift (`cranelift`
//! feature, x86-64 only).
//!
//! Two entry points produce a [`CompiledBlock`] with the same System V entry
//! ABI and linked exits as the baseline x86-64 backend:
//!
//! - [`compile_direct_cranelift`] translates decoded guest instructions,
//!   including integer loads and stores, for the `ContigArena` backend.
//!   [`compile_block_for`](crate::x86_64::compile_block_for) calls it for
//!   `ContigArena` blocks of at least [`min_instrs`] instructions that end in
//!   a branch or direct jump.
//! - [`compile_ir_cranelift`] translates an [`ir::Block`] without memory ops.
//!   The baseline compiler does not call it; tests use it.
//!
//! The Cranelift function computes the block body and returns an exit index;
//! a small x86-64 wrapper turns that index into the standard linked exit.
//! Anything the translator does not handle makes it return `None`, and the
//! caller falls back to the baseline backend.

use std::mem::offset_of;
use std::sync::atomic::{AtomicU64, Ordering};

use cranelift_codegen::ir::{condcodes::IntCC, types, AbiParam, InstBuilder, MemFlags, Value};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use risky_core::Cpu64;

use crate::ir::{self, Block, IrOp, Terminator, ValueId};
use crate::x86_64::CompiledBlock;
use risky_core::Instr;

// Process-wide counters reported by `coverage`: blocks offered to the
// direct Cranelift path and blocks it compiled.
static BLOCKS_SEEN: AtomicU64 = AtomicU64::new(0);
static BLOCKS_HIT: AtomicU64 = AtomicU64::new(0);

/// Count one block offered to [`compile_direct_cranelift`]. Updates the
/// counters read by [`coverage`].
pub fn note_block() {
    BLOCKS_SEEN.fetch_add(1, Ordering::Relaxed);
}
/// Count one block that [`compile_direct_cranelift`] compiled. Updates the
/// counters read by [`coverage`].
pub fn note_hit() {
    BLOCKS_HIT.fetch_add(1, Ordering::Relaxed);
}
/// `(compiled, offered)` block counts recorded by [`note_hit`] and
/// [`note_block`] since process start, across all threads.
#[must_use]
pub fn coverage() -> (u64, u64) {
    (BLOCKS_HIT.load(Ordering::Relaxed), BLOCKS_SEEN.load(Ordering::Relaxed))
}

/// Minimum retired-instruction count of a block before the baseline compiler
/// offers it to [`compile_direct_cranelift`].
///
/// Read once per process from the `RISKY_CLIF_MIN_INSTRS` environment
/// variable; 8 if unset or unparsable. Smaller blocks stay on the baseline
/// backend because Cranelift compilation and the wrapper's per-entry
/// register load and store cost more than they save.
#[must_use]
pub fn min_instrs() -> u32 {
    static MIN: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("RISKY_CLIF_MIN_INSTRS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(8)
    })
}

pub(crate) fn xreg_off(i: u8) -> i32 {
    (offset_of!(Cpu64, xregs) + (i as usize) * 8) as i32
}
pub(crate) fn pc_off() -> i32 {
    offset_of!(Cpu64, pc) as i32
}
pub(crate) fn instret_off() -> i32 {
    offset_of!(Cpu64, instret) as i32
}

struct Tr<'a> {
    b: FunctionBuilder<'a>,
    cpu: Value,
    vals: Vec<Value>,
}

impl Tr<'_> {
    fn v(&self, id: ValueId) -> Value {
        self.vals[id.idx()]
    }
    fn ld_x(&mut self, r: u8) -> Value {
        if r == 0 {
            return self.b.ins().iconst(types::I64, 0);
        }
        self.b.ins().load(types::I64, MemFlags::trusted(), self.cpu, xreg_off(r))
    }
    fn sext_w(&mut self, v: Value) -> Value {
        let lo = self.b.ins().ireduce(types::I32, v);
        self.b.ins().sextend(types::I64, lo)
    }
    // RISC-V no-trap div/rem: sanitize the divisor so the hardware op
    // never sees a trapping input, then select the spec result.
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

    fn emit(&mut self, op: IrOp) -> Option<Value> {
        Some(match op {
            IrOp::ReadXreg(r) => self.ld_x(r),
            IrOp::ConstI64(c) => self.b.ins().iconst(types::I64, c),
            IrOp::Add(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().iadd(a, b) }
            IrOp::Sub(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().isub(a, b) }
            IrOp::And(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().band(a, b) }
            IrOp::Or(a, b)  => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().bor(a, b) }
            IrOp::Xor(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().bxor(a, b) }
            IrOp::AddI(a, i) => { let a = self.v(a); self.b.ins().iadd_imm(a, i) }
            IrOp::AndI(a, i) => { let a = self.v(a); self.b.ins().band_imm(a, i) }
            IrOp::OrI(a, i)  => { let a = self.v(a); self.b.ins().bor_imm(a, i) }
            IrOp::XorI(a, i) => { let a = self.v(a); self.b.ins().bxor_imm(a, i) }
            IrOp::SltS(a, b) => { let (a, b) = (self.v(a), self.v(b)); let c = self.b.ins().icmp(IntCC::SignedLessThan, a, b); self.b.ins().uextend(types::I64, c) }
            IrOp::SltU(a, b) => { let (a, b) = (self.v(a), self.v(b)); let c = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b); self.b.ins().uextend(types::I64, c) }
            IrOp::SltIS(a, i) => { let a = self.v(a); let c = self.b.ins().icmp_imm(IntCC::SignedLessThan, a, i); self.b.ins().uextend(types::I64, c) }
            IrOp::SltIU(a, i) => { let a = self.v(a); let c = self.b.ins().icmp_imm(IntCC::UnsignedLessThan, a, i); self.b.ins().uextend(types::I64, c) }
            IrOp::Sll(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().ishl(a, b) }
            IrOp::Srl(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().ushr(a, b) }
            IrOp::Sra(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().sshr(a, b) }
            IrOp::SllI(a, s) => { let a = self.v(a); self.b.ins().ishl_imm(a, s as i64) }
            IrOp::SrlI(a, s) => { let a = self.v(a); self.b.ins().ushr_imm(a, s as i64) }
            IrOp::SraI(a, s) => { let a = self.v(a); self.b.ins().sshr_imm(a, s as i64) }
            IrOp::SllW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let m = self.b.ins().band_imm(b, 31); let r = self.b.ins().ishl(a, m); self.sext_w(r) }
            IrOp::SrlW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let lo = self.b.ins().uextend(types::I64, a32); let m = self.b.ins().band_imm(b, 31); let r = self.b.ins().ushr(lo, m); self.sext_w(r) }
            IrOp::SraW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let lo32 = self.b.ins().ireduce(types::I32, a); let bm = self.b.ins().band_imm(b, 31); let m32 = self.b.ins().ireduce(types::I32, bm); let r = self.b.ins().sshr(lo32, m32); self.b.ins().sextend(types::I64, r) }
            IrOp::SllIW(a, s) => { let a = self.v(a); let r = self.b.ins().ishl_imm(a, (s & 31) as i64); self.sext_w(r) }
            IrOp::SrlIW(a, s) => { let a = self.v(a); let a32 = self.b.ins().ireduce(types::I32, a); let lo = self.b.ins().uextend(types::I64, a32); let r = self.b.ins().ushr_imm(lo, (s & 31) as i64); self.sext_w(r) }
            IrOp::SraIW(a, s) => { let a = self.v(a); let lo32 = self.b.ins().ireduce(types::I32, a); let r = self.b.ins().sshr_imm(lo32, (s & 31) as i64); self.b.ins().sextend(types::I64, r) }
            IrOp::AddIW(a, i) => { let a = self.v(a); let r = self.b.ins().iadd_imm(a, i); self.sext_w(r) }
            IrOp::AddW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let r = self.b.ins().iadd(a, b); self.sext_w(r) }
            IrOp::SubW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let r = self.b.ins().isub(a, b); self.sext_w(r) }
            IrOp::Mul(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.b.ins().imul(a, b) }
            IrOp::Mulh(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a = self.b.ins().sextend(types::I128, a); let b = self.b.ins().sextend(types::I128, b); let p = self.b.ins().imul(a, b); let hi = self.b.ins().sshr_imm(p, 64); self.b.ins().ireduce(types::I64, hi) }
            IrOp::Mulhu(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a = self.b.ins().uextend(types::I128, a); let b = self.b.ins().uextend(types::I128, b); let p = self.b.ins().imul(a, b); let hi = self.b.ins().ushr_imm(p, 64); self.b.ins().ireduce(types::I64, hi) }
            IrOp::Mulhsu(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a = self.b.ins().sextend(types::I128, a); let b = self.b.ins().uextend(types::I128, b); let p = self.b.ins().imul(a, b); let hi = self.b.ins().sshr_imm(p, 64); self.b.ins().ireduce(types::I64, hi) }
            IrOp::Div(a, b)  => { let (a, b) = (self.v(a), self.v(b)); self.safe_div(a, b, true) }
            IrOp::Divu(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.safe_div(a, b, false) }
            IrOp::Rem(a, b)  => { let (a, b) = (self.v(a), self.v(b)); self.safe_rem(a, b, true) }
            IrOp::Remu(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.safe_rem(a, b, false) }
            IrOp::MulW(a, b)  => { let (a, b) = (self.v(a), self.v(b)); let r = self.b.ins().imul(a, b); self.sext_w(r) }
            IrOp::DivW(a, b)  => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().sextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().sextend(types::I64, b32); let r = self.safe_div(a, b, true); self.sext_w(r) }
            IrOp::DivuW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().uextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().uextend(types::I64, b32); let r = self.safe_div(a, b, false); self.sext_w(r) }
            IrOp::RemW(a, b)  => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().sextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().sextend(types::I64, b32); let r = self.safe_rem(a, b, true); self.sext_w(r) }
            IrOp::RemuW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().uextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().uextend(types::I64, b32); let r = self.safe_rem(a, b, false); self.sext_w(r) }
            // Memory / indirect not handled in tier-2 yet — bail so the
            // caller keeps the stack-slot/direct path.
            IrOp::Load { .. } | IrOp::Store { .. } => return None,
        })
    }
}

// ---------------------------------------------------------------------------
// direct (Instr-level) translation with guest memory support.
//
// Unlike `compile_ir_cranelift` (which consumes the post-CSE IR and must
// bail on memory ops because the IR does not carry per-instruction
// architectural state), this path translates straight from the decoded
// instruction list. During translation we know, at every instruction
// boundary, exactly which xregs are dirty and which SSA value holds each —
// so every memory op gets an inline ContigArena fast-window check whose miss
// path flushes precisely the retired-so-far state (dirty regs, pc,
// instret) and bails to the interpreter with exit code 2. Hits stay
// inline. Cranelift's egraph pass provides GVN/alias analysis over the
// whole block, so bodies keep values in host registers between memory ops.
// ---------------------------------------------------------------------------

pub(crate) fn arena_load_base_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_base) as i32
}
pub(crate) fn arena_load_size_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_size) as i32
}
pub(crate) fn arena_load_host_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_load_host_ptr) as i32
}
pub(crate) fn arena_store_base_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_base) as i32
}
pub(crate) fn arena_store_size_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_size) as i32
}
pub(crate) fn arena_store_host_off() -> i32 {
    core::mem::offset_of!(risky_memory::ContigArena, jit_fast_host_ptr) as i32
}

/// A pending cold fault exit: flush `dirty` (xreg, value-at-that-point),
/// set pc, bump instret by `retired_before`, return 2 (bail).
struct FaultExit {
    blk: cranelift_codegen::ir::Block,
    pc: u64,
    retired_before: u32,
    dirty: Vec<(u8, Value)>,
}

struct DTr<'a> {
    b: FunctionBuilder<'a>,
    cpu: Value,
    regs: [Option<Value>; 32],
    dirty: [bool; 32],
    load_win: Option<(Value, Value, Value)>,  // (base, size, host)
    store_win: Option<(Value, Value, Value)>, // (base, size, host)
    faults: Vec<FaultExit>,
}

impl DTr<'_> {
    fn rd(&mut self, r: u8) -> Value {
        if r == 0 {
            return self.b.ins().iconst(types::I64, 0);
        }
        if let Some(v) = self.regs[r as usize] {
            return v;
        }
        let v = self.b.ins().load(types::I64, MemFlags::trusted(), self.cpu, xreg_off(r));
        self.regs[r as usize] = Some(v);
        v
    }
    fn wr(&mut self, r: u8, v: Value) {
        if r != 0 {
            self.regs[r as usize] = Some(v);
            self.dirty[r as usize] = true;
        }
    }
    fn dirty_snapshot(&self) -> Vec<(u8, Value)> {
        (1..32u8)
            .filter(|&r| self.dirty[r as usize])
            .map(|r| (r, self.regs[r as usize].expect("dirty implies cached")))
            .collect()
    }
    fn flush_dirty(&mut self) {
        for r in 1..32u8 {
            if self.dirty[r as usize] {
                let v = self.regs[r as usize].expect("dirty implies cached");
                self.b.ins().store(MemFlags::trusted(), v, self.cpu, xreg_off(r));
            }
        }
    }
    fn sext_w(&mut self, v: Value) -> Value {
        let lo = self.b.ins().ireduce(types::I32, v);
        self.b.ins().sextend(types::I64, lo)
    }

    /// Bounds-check `rs1 + imm` against the given window; on hit return the
    /// host address, on miss branch to a fresh fault block recorded with
    /// the current precise state.
    #[allow(clippy::too_many_arguments)]
    fn checked_host_addr(
        &mut self,
        rs1: u8,
        imm: i64,
        width: u8,
        win: (Value, Value, Value),
        pc: u64,
        retired_before: u32,
        store: bool,
    ) -> Value {
        let (wbase, wsize, whost) = win;
        let base = self.rd(rs1);
        let addr = self.b.ins().iadd_imm(base, imm);
        let off = self.b.ins().isub(addr, wbase);
        let mut ok = self.b.ins().icmp(IntCC::UnsignedLessThan, off, wsize);
        if width > 1 {
            let end = self.b.ins().iadd_imm(off, i64::from(width - 1));
            let ok2 = self.b.ins().icmp(IntCC::UnsignedLessThan, end, wsize);
            ok = self.b.ins().band(ok, ok2);
            // Misaligned guest addresses bail to the interpreter, which
            // raises MisalignedLoad/MisalignedStore.
            let low = self.b.ins().band_imm(addr, i64::from(width - 1));
            let aligned = self.b.ins().icmp_imm(IntCC::Equal, low, 0);
            ok = self.b.ins().band(ok, aligned);
        }
        if store {
            // A store to the 8-byte granule of an LR reservation bails, so the
            // interpreter performs it and clears the reservation.
            let granule = self.b.ins().band_imm(addr, -8);
            let reserved = self.b.ins().load(
                types::I64,
                MemFlags::trusted(),
                self.cpu,
                offset_of!(Cpu64, jit_reservation_granule) as i32,
            );
            let clear = self.b.ins().icmp(IntCC::NotEqual, granule, reserved);
            ok = self.b.ins().band(ok, clear);
        }
        let cont = self.b.create_block();
        let fault = self.b.create_block();
        self.b.ins().brif(ok, cont, &[], fault, &[]);
        self.b.seal_block(cont);
        self.b.seal_block(fault);
        self.faults.push(FaultExit {
            blk: fault,
            pc,
            retired_before,
            dirty: self.dirty_snapshot(),
        });
        self.b.switch_to_block(cont);
        self.b.ins().iadd(whost, off)
    }
}

// Free-fn math helpers shared by the direct path (RISC-V no-trap div/rem).
pub(crate) fn cl_safe_div(b: &mut FunctionBuilder, a: Value, d: Value, signed: bool) -> Value {
    let zero = b.ins().iconst(types::I64, 0);
    let one = b.ins().iconst(types::I64, 1);
    let is_zero = b.ins().icmp(IntCC::Equal, d, zero);
    if signed {
        let (is_ov, safe_d) = cl_ov_guard(b, a, d, is_zero, one);
        let raw = b.ins().sdiv(a, safe_d);
        let neg1 = b.ins().iconst(types::I64, -1);
        let r = b.ins().select(is_zero, neg1, raw);
        b.ins().select(is_ov, a, r)
    } else {
        let safe_d = b.ins().select(is_zero, one, d);
        let raw = b.ins().udiv(a, safe_d);
        let allones = b.ins().iconst(types::I64, -1);
        b.ins().select(is_zero, allones, raw)
    }
}
pub(crate) fn cl_safe_rem(b: &mut FunctionBuilder, a: Value, d: Value, signed: bool) -> Value {
    let zero = b.ins().iconst(types::I64, 0);
    let one = b.ins().iconst(types::I64, 1);
    let is_zero = b.ins().icmp(IntCC::Equal, d, zero);
    if signed {
        let (is_ov, safe_d) = cl_ov_guard(b, a, d, is_zero, one);
        let raw = b.ins().srem(a, safe_d);
        let r = b.ins().select(is_zero, a, raw);
        b.ins().select(is_ov, zero, r)
    } else {
        let safe_d = b.ins().select(is_zero, one, d);
        let raw = b.ins().urem(a, safe_d);
        b.ins().select(is_zero, a, raw)
    }
}
pub(crate) fn cl_ov_guard(
    b: &mut FunctionBuilder,
    a: Value,
    d: Value,
    is_zero: Value,
    one: Value,
) -> (Value, Value) {
    let imin = b.ins().iconst(types::I64, i64::MIN);
    let neg1 = b.ins().iconst(types::I64, -1);
    let a_min = b.ins().icmp(IntCC::Equal, a, imin);
    let d_neg1 = b.ins().icmp(IntCC::Equal, d, neg1);
    let is_ov = b.ins().band(a_min, d_neg1);
    let bad = b.ins().bor(is_zero, is_ov);
    let safe_d = b.ins().select(bad, one, d);
    (is_ov, safe_d)
}

/// Instructions the direct path can translate (RV64IM + loads/stores +
/// fences + the straight-line fused forms).
pub(crate) fn direct_supported(i: &Instr) -> bool {
    use Instr as I;
    matches!(
        i,
        I::Lui { .. } | I::Auipc { .. }
            | I::Addi { .. } | I::Addiw { .. } | I::Andi { .. } | I::Ori { .. } | I::Xori { .. }
            | I::Slti { .. } | I::Sltiu { .. }
            | I::Slli { .. } | I::Srli { .. } | I::Srai { .. }
            | I::Slliw { .. } | I::Srliw { .. } | I::Sraiw { .. }
            | I::Add { .. } | I::Sub { .. } | I::And { .. } | I::Or { .. } | I::Xor { .. }
            | I::Sll { .. } | I::Srl { .. } | I::Sra { .. } | I::Slt { .. } | I::Sltu { .. }
            | I::Addw { .. } | I::Subw { .. } | I::Sllw { .. } | I::Srlw { .. } | I::Sraw { .. }
            | I::Mul { .. } | I::Mulw { .. } | I::Mulh { .. } | I::Mulhu { .. } | I::Mulhsu { .. }
            | I::Div { .. } | I::Divu { .. } | I::Rem { .. } | I::Remu { .. }
            | I::Divw { .. } | I::Divuw { .. } | I::Remw { .. } | I::Remuw { .. }
            | I::Lb { .. } | I::Lbu { .. } | I::Lh { .. } | I::Lhu { .. }
            | I::Lw { .. } | I::Lwu { .. } | I::Ld { .. }
            | I::Sb { .. } | I::Sh { .. } | I::Sw { .. } | I::Sd { .. }
            | I::Fence | I::FenceI
            | I::FusedAuipcAddi { .. } | I::FusedLuiAddi { .. }
            | I::FusedZext32 { .. } | I::FusedSext32 { .. }
    )
}

/// Compile one guest block from decoded instructions.
///
/// `body` holds the instructions before the terminator as
/// `(pc, instruction, length)`; `instr_count` includes the terminator. Guest
/// loads and stores are checked against the `ContigArena` `jit_load_*` and
/// `jit_fast_*` windows, so the result may only be entered with a
/// [`ContigArena`](risky_memory::ContigArena). A misaligned access, or one
/// not entirely inside the window, writes back precise state (`cpu.pc` at the access, `cpu.instret` counting
/// the instructions before it) and returns `STOP_UNSUPPORTED` so the
/// interpreter can execute the access.
///
/// Returns `None` if a body instruction is outside the set accepted by the
/// direct path (RV64IM, integer loads and stores, `fence`, `fence.i`, and the
/// fused forms), the terminator is [`TerminatorSpec::Indirect`] or uses an
/// unsupported condition, or Cranelift fails or emits code that needs
/// relocations.
///
/// [`TerminatorSpec::Indirect`]: crate::lower::TerminatorSpec::Indirect
#[must_use]
pub fn compile_direct_cranelift(
    start_pc: u64,
    end_pc: u64,
    body: &[(u64, Instr, u64)],
    term: &crate::lower::TerminatorSpec,
    instr_count: u32,
) -> Option<CompiledBlock> {
    use crate::lower::TerminatorSpec as T;
    // Validate everything up-front so we never abandon a half-built func.
    if body.iter().any(|(_, i, _)| !direct_supported(i)) {
        return None;
    }
    let exits: Vec<u64> = match *term {
        T::Jump { target_pc, .. } => vec![target_pc],
        T::Branch { cond, taken_pc, fall_pc, .. } => {
            cond_cc(cond)?;
            vec![fall_pc, taken_pc]
        }
        T::Indirect { .. } => return None,
    };
    let has_load = body.iter().any(|(_, i, _)| {
        matches!(
            i,
            Instr::Lb { .. } | Instr::Lbu { .. } | Instr::Lh { .. } | Instr::Lhu { .. }
                | Instr::Lw { .. } | Instr::Lwu { .. } | Instr::Ld { .. }
        )
    });
    let has_store = body
        .iter()
        .any(|(_, i, _)| matches!(i, Instr::Sb { .. } | Instr::Sh { .. } | Instr::Sw { .. } | Instr::Sd { .. }));

    let isa = host_isa();
    let ptr = isa.pointer_type();
    let mut ctx = Context::new();
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let mut fbctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.seal_block(entry);
        let cpu = b.block_params(entry)[0];
        let mem = b.block_params(entry)[1];
        let mut t = DTr {
            b,
            cpu,
            regs: [None; 32],
            dirty: [false; 32],
            load_win: None,
            store_win: None,
            faults: Vec::new(),
        };
        // Hoist the fast-window descriptors once per block. Sound because
        // nothing inline can change them: a window change only happens in
        // slow-path helpers, and our miss path bails to the interpreter.
        if has_load {
            let wb = t.b.ins().load(types::I64, MemFlags::trusted(), mem, arena_load_base_off());
            let ws = t.b.ins().load(types::I64, MemFlags::trusted(), mem, arena_load_size_off());
            let wh = t.b.ins().load(types::I64, MemFlags::trusted(), mem, arena_load_host_off());
            t.load_win = Some((wb, ws, wh));
        }
        if has_store {
            let wb = t.b.ins().load(types::I64, MemFlags::trusted(), mem, arena_store_base_off());
            let ws = t.b.ins().load(types::I64, MemFlags::trusted(), mem, arena_store_size_off());
            let wh = t.b.ins().load(types::I64, MemFlags::trusted(), mem, arena_store_host_off());
            t.store_win = Some((wb, ws, wh));
        }

        let mut retired: u32 = 0;
        for &(pc, instr, len) in body {
            translate_direct(&mut t, instr, pc, retired);
            retired += if len == 8 { 2 } else { 1 };
        }

        // Terminator: read operands, flush precise state, set pc, return
        // the exit index.
        match *term {
            T::Jump { target_pc, link_reg, link_pc } => {
                if link_reg != 0 {
                    let v = t.b.ins().iconst(types::I64, link_pc as i64);
                    t.wr(link_reg, v);
                }
                t.flush_dirty();
                let cur = t.b.ins().load(types::I64, MemFlags::trusted(), t.cpu, instret_off());
                let new = t.b.ins().iadd_imm(cur, i64::from(instr_count));
                t.b.ins().store(MemFlags::trusted(), new, t.cpu, instret_off());
                let tp = t.b.ins().iconst(types::I64, target_pc as i64);
                t.b.ins().store(MemFlags::trusted(), tp, t.cpu, pc_off());
                let z = t.b.ins().iconst(types::I64, 0);
                t.b.ins().return_(&[z]);
            }
            T::Branch { cond, rs1, rs2, taken_pc, fall_pc } => {
                let cc = cond_cc(cond).expect("pre-validated");
                let l = t.rd(rs1);
                let r = t.rd(rs2);
                t.flush_dirty();
                let cur = t.b.ins().load(types::I64, MemFlags::trusted(), t.cpu, instret_off());
                let new = t.b.ins().iadd_imm(cur, i64::from(instr_count));
                t.b.ins().store(MemFlags::trusted(), new, t.cpu, instret_off());
                let taken = t.b.ins().icmp(cc, l, r);
                let tp = t.b.ins().iconst(types::I64, taken_pc as i64);
                let fp = t.b.ins().iconst(types::I64, fall_pc as i64);
                let pcv = t.b.ins().select(taken, tp, fp);
                t.b.ins().store(MemFlags::trusted(), pcv, t.cpu, pc_off());
                let ex = t.b.ins().uextend(types::I64, taken);
                t.b.ins().return_(&[ex]);
            }
            T::Indirect { .. } => unreachable!("pre-validated"),
        }

        // Cold fault exits: precise flush + pc + partial instret, bail(2).
        let faults = std::mem::take(&mut t.faults);
        for f in faults {
            t.b.switch_to_block(f.blk);
            for &(r, v) in &f.dirty {
                t.b.ins().store(MemFlags::trusted(), v, t.cpu, xreg_off(r));
            }
            let pv = t.b.ins().iconst(types::I64, f.pc as i64);
            t.b.ins().store(MemFlags::trusted(), pv, t.cpu, pc_off());
            if f.retired_before > 0 {
                let cur = t.b.ins().load(types::I64, MemFlags::trusted(), t.cpu, instret_off());
                let new = t.b.ins().iadd_imm(cur, i64::from(f.retired_before));
                t.b.ins().store(MemFlags::trusted(), new, t.cpu, instret_off());
            }
            let two = t.b.ins().iconst(types::I64, 2);
            t.b.ins().return_(&[two]);
        }
        t.b.finalize();
    }

    let mut ctrl = cranelift_codegen::control::ControlPlane::default();
    let compiled = ctx.compile(&*isa, &mut ctrl).ok()?;
    if !compiled.buffer.relocs().is_empty() {
        return None;
    }
    let bytes = compiled.code_buffer().to_vec();
    Some(crate::x86_64::wrap_linked_body(start_pc, end_pc, instr_count, &bytes, &exits, true))
}

/// Translate one straight-line instruction in the direct path.
fn translate_direct(t: &mut DTr, i: Instr, pc: u64, retired_before: u32) {
    use Instr as I;
    match i {
        I::Lui { rd, imm } | I::FusedLuiAddi { rd, imm } => { let v = t.b.ins().iconst(types::I64, imm); t.wr(rd, v); }
        I::Auipc { rd, imm } | I::FusedAuipcAddi { rd, imm } => { let v = t.b.ins().iconst(types::I64, pc.wrapping_add(imm as u64) as i64); t.wr(rd, v); }
        I::FusedZext32 { rd, rs1 } => { let a = t.rd(rs1); let lo = t.b.ins().ireduce(types::I32, a); let v = t.b.ins().uextend(types::I64, lo); t.wr(rd, v); }
        I::FusedSext32 { rd, rs1 } => { let a = t.rd(rs1); let v = t.sext_w(a); t.wr(rd, v); }
        I::Addi { rd, rs1, imm } => { let a = t.rd(rs1); let v = t.b.ins().iadd_imm(a, imm); t.wr(rd, v); }
        I::Addiw { rd, rs1, imm } => { let a = t.rd(rs1); let s = t.b.ins().iadd_imm(a, imm); let v = t.sext_w(s); t.wr(rd, v); }
        I::Andi { rd, rs1, imm } => { let a = t.rd(rs1); let v = t.b.ins().band_imm(a, imm); t.wr(rd, v); }
        I::Ori { rd, rs1, imm } => { let a = t.rd(rs1); let v = t.b.ins().bor_imm(a, imm); t.wr(rd, v); }
        I::Xori { rd, rs1, imm } => { let a = t.rd(rs1); let v = t.b.ins().bxor_imm(a, imm); t.wr(rd, v); }
        I::Slti { rd, rs1, imm } => { let a = t.rd(rs1); let c = t.b.ins().icmp_imm(IntCC::SignedLessThan, a, imm); let v = t.b.ins().uextend(types::I64, c); t.wr(rd, v); }
        I::Sltiu { rd, rs1, imm } => { let a = t.rd(rs1); let c = t.b.ins().icmp_imm(IntCC::UnsignedLessThan, a, imm); let v = t.b.ins().uextend(types::I64, c); t.wr(rd, v); }
        I::Slli { rd, rs1, shamt } => { let a = t.rd(rs1); let v = t.b.ins().ishl_imm(a, i64::from(shamt)); t.wr(rd, v); }
        I::Srli { rd, rs1, shamt } => { let a = t.rd(rs1); let v = t.b.ins().ushr_imm(a, i64::from(shamt)); t.wr(rd, v); }
        I::Srai { rd, rs1, shamt } => { let a = t.rd(rs1); let v = t.b.ins().sshr_imm(a, i64::from(shamt)); t.wr(rd, v); }
        I::Slliw { rd, rs1, shamt } => { let a = t.rd(rs1); let s = t.b.ins().ishl_imm(a, i64::from(shamt & 31)); let v = t.sext_w(s); t.wr(rd, v); }
        I::Srliw { rd, rs1, shamt } => { let a = t.rd(rs1); let a32 = t.b.ins().ireduce(types::I32, a); let lo = t.b.ins().uextend(types::I64, a32); let s = t.b.ins().ushr_imm(lo, i64::from(shamt & 31)); let v = t.sext_w(s); t.wr(rd, v); }
        I::Sraiw { rd, rs1, shamt } => { let a = t.rd(rs1); let lo32 = t.b.ins().ireduce(types::I32, a); let r = t.b.ins().sshr_imm(lo32, i64::from(shamt & 31)); let v = t.b.ins().sextend(types::I64, r); t.wr(rd, v); }
        I::Add { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = t.b.ins().iadd(a, c); t.wr(rd, v); }
        I::Sub { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = t.b.ins().isub(a, c); t.wr(rd, v); }
        I::And { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = t.b.ins().band(a, c); t.wr(rd, v); }
        I::Or { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = t.b.ins().bor(a, c); t.wr(rd, v); }
        I::Xor { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = t.b.ins().bxor(a, c); t.wr(rd, v); }
        I::Sll { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let m = t.b.ins().band_imm(c, 63); let v = t.b.ins().ishl(a, m); t.wr(rd, v); }
        I::Srl { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let m = t.b.ins().band_imm(c, 63); let v = t.b.ins().ushr(a, m); t.wr(rd, v); }
        I::Sra { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let m = t.b.ins().band_imm(c, 63); let v = t.b.ins().sshr(a, m); t.wr(rd, v); }
        I::Slt { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let cmp = t.b.ins().icmp(IntCC::SignedLessThan, a, c); let v = t.b.ins().uextend(types::I64, cmp); t.wr(rd, v); }
        I::Sltu { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let cmp = t.b.ins().icmp(IntCC::UnsignedLessThan, a, c); let v = t.b.ins().uextend(types::I64, cmp); t.wr(rd, v); }
        I::Addw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let s = t.b.ins().iadd(a, c); let v = t.sext_w(s); t.wr(rd, v); }
        I::Subw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let s = t.b.ins().isub(a, c); let v = t.sext_w(s); t.wr(rd, v); }
        I::Sllw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let m = t.b.ins().band_imm(c, 31); let s = t.b.ins().ishl(a, m); let v = t.sext_w(s); t.wr(rd, v); }
        I::Srlw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a32 = t.b.ins().ireduce(types::I32, a); let lo = t.b.ins().uextend(types::I64, a32); let m = t.b.ins().band_imm(c, 31); let s = t.b.ins().ushr(lo, m); let v = t.sext_w(s); t.wr(rd, v); }
        I::Sraw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let lo32 = t.b.ins().ireduce(types::I32, a); let bm = t.b.ins().band_imm(c, 31); let m32 = t.b.ins().ireduce(types::I32, bm); let r = t.b.ins().sshr(lo32, m32); let v = t.b.ins().sextend(types::I64, r); t.wr(rd, v); }
        I::Mul { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = t.b.ins().imul(a, c); t.wr(rd, v); }
        I::Mulw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let s = t.b.ins().imul(a, c); let v = t.sext_w(s); t.wr(rd, v); }
        I::Mulh { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a = t.b.ins().sextend(types::I128, a); let c = t.b.ins().sextend(types::I128, c); let p = t.b.ins().imul(a, c); let hi = t.b.ins().sshr_imm(p, 64); let v = t.b.ins().ireduce(types::I64, hi); t.wr(rd, v); }
        I::Mulhu { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a = t.b.ins().uextend(types::I128, a); let c = t.b.ins().uextend(types::I128, c); let p = t.b.ins().imul(a, c); let hi = t.b.ins().ushr_imm(p, 64); let v = t.b.ins().ireduce(types::I64, hi); t.wr(rd, v); }
        I::Mulhsu { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a = t.b.ins().sextend(types::I128, a); let c = t.b.ins().uextend(types::I128, c); let p = t.b.ins().imul(a, c); let hi = t.b.ins().sshr_imm(p, 64); let v = t.b.ins().ireduce(types::I64, hi); t.wr(rd, v); }
        I::Div { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = cl_safe_div(&mut t.b, a, c, true); t.wr(rd, v); }
        I::Divu { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = cl_safe_div(&mut t.b, a, c, false); t.wr(rd, v); }
        I::Rem { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = cl_safe_rem(&mut t.b, a, c, true); t.wr(rd, v); }
        I::Remu { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let v = cl_safe_rem(&mut t.b, a, c, false); t.wr(rd, v); }
        I::Divw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a32 = t.b.ins().ireduce(types::I32, a); let a = t.b.ins().sextend(types::I64, a32); let c32 = t.b.ins().ireduce(types::I32, c); let c = t.b.ins().sextend(types::I64, c32); let r = cl_safe_div(&mut t.b, a, c, true); let v = t.sext_w(r); t.wr(rd, v); }
        I::Divuw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a32 = t.b.ins().ireduce(types::I32, a); let a = t.b.ins().uextend(types::I64, a32); let c32 = t.b.ins().ireduce(types::I32, c); let c = t.b.ins().uextend(types::I64, c32); let r = cl_safe_div(&mut t.b, a, c, false); let v = t.sext_w(r); t.wr(rd, v); }
        I::Remw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a32 = t.b.ins().ireduce(types::I32, a); let a = t.b.ins().sextend(types::I64, a32); let c32 = t.b.ins().ireduce(types::I32, c); let c = t.b.ins().sextend(types::I64, c32); let r = cl_safe_rem(&mut t.b, a, c, true); let v = t.sext_w(r); t.wr(rd, v); }
        I::Remuw { rd, rs1, rs2 } => { let (a, c) = (t.rd(rs1), t.rd(rs2)); let a32 = t.b.ins().ireduce(types::I32, a); let a = t.b.ins().uextend(types::I64, a32); let c32 = t.b.ins().ireduce(types::I32, c); let c = t.b.ins().uextend(types::I64, c32); let r = cl_safe_rem(&mut t.b, a, c, false); let v = t.sext_w(r); t.wr(rd, v); }
        I::Lb { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 1, w, pc, retired_before, false); let x = t.b.ins().load(types::I8, MemFlags::trusted(), p, 0); let v = t.b.ins().sextend(types::I64, x); t.wr(rd, v); }
        I::Lbu { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 1, w, pc, retired_before, false); let x = t.b.ins().load(types::I8, MemFlags::trusted(), p, 0); let v = t.b.ins().uextend(types::I64, x); t.wr(rd, v); }
        I::Lh { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 2, w, pc, retired_before, false); let x = t.b.ins().load(types::I16, MemFlags::trusted(), p, 0); let v = t.b.ins().sextend(types::I64, x); t.wr(rd, v); }
        I::Lhu { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 2, w, pc, retired_before, false); let x = t.b.ins().load(types::I16, MemFlags::trusted(), p, 0); let v = t.b.ins().uextend(types::I64, x); t.wr(rd, v); }
        I::Lw { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 4, w, pc, retired_before, false); let x = t.b.ins().load(types::I32, MemFlags::trusted(), p, 0); let v = t.b.ins().sextend(types::I64, x); t.wr(rd, v); }
        I::Lwu { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 4, w, pc, retired_before, false); let x = t.b.ins().load(types::I32, MemFlags::trusted(), p, 0); let v = t.b.ins().uextend(types::I64, x); t.wr(rd, v); }
        I::Ld { rd, rs1, imm } => { let w = t.load_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 8, w, pc, retired_before, false); let v = t.b.ins().load(types::I64, MemFlags::trusted(), p, 0); t.wr(rd, v); }
        I::Sb { rs1, rs2, imm } => { let w = t.store_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 1, w, pc, retired_before, true); let x = t.rd(rs2); let x8 = t.b.ins().ireduce(types::I8, x); t.b.ins().store(MemFlags::trusted(), x8, p, 0); }
        I::Sh { rs1, rs2, imm } => { let w = t.store_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 2, w, pc, retired_before, true); let x = t.rd(rs2); let x16 = t.b.ins().ireduce(types::I16, x); t.b.ins().store(MemFlags::trusted(), x16, p, 0); }
        I::Sw { rs1, rs2, imm } => { let w = t.store_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 4, w, pc, retired_before, true); let x = t.rd(rs2); let x32 = t.b.ins().ireduce(types::I32, x); t.b.ins().store(MemFlags::trusted(), x32, p, 0); }
        I::Sd { rs1, rs2, imm } => { let w = t.store_win.expect("scanned"); let p = t.checked_host_addr(rs1, imm, 8, w, pc, retired_before, true); let x = t.rd(rs2); t.b.ins().store(MemFlags::trusted(), x, p, 0); }
        I::Fence | I::FenceI => {}
        other => unreachable!("direct_supported pre-validated: {other:?}"),
    }
}

pub(crate) fn host_isa() -> cranelift_codegen::isa::OwnedTargetIsa {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").unwrap();
    cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap()
}

pub(crate) fn cond_cc(c: ir::Cond) -> Option<IntCC> {
    use ir::Cond;
    Some(match c {
        Cond::EQ => IntCC::Equal,
        Cond::NE => IntCC::NotEqual,
        Cond::LT => IntCC::SignedLessThan,
        Cond::GE => IntCC::SignedGreaterThanOrEqual,
        Cond::LO => IntCC::UnsignedLessThan,
        Cond::HS => IntCC::UnsignedGreaterThanOrEqual,
        _ => return None,
    })
}

/// Compile an IR block through Cranelift.
///
/// The code reads `ReadXreg` values from `cpu.xregs`, writes
/// [`live_out`](ir::Block::live_out), adds `instr_count` to `cpu.instret`,
/// sets `cpu.pc`, and leaves through linked exits like a baseline block. It
/// does not touch guest memory, so it can be entered with either memory
/// type.
///
/// Returns `None` if the block contains `Load` or `Store`, the terminator is
/// [`Indirect`](ir::Terminator::Indirect), a branch condition is not `EQ`,
/// `NE`, `LT`, `GE`, `LO`, or `HS`, or Cranelift fails or emits code that
/// needs relocations.
#[must_use]
pub fn compile_ir_cranelift(block: &Block) -> Option<CompiledBlock> {
    if matches!(block.terminator, Terminator::Indirect { .. }) {
        return None;
    }
    let isa = host_isa();
    let ptr = isa.pointer_type();
    let mut ctx = Context::new();
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.params.push(AbiParam::new(ptr));
    ctx.func.signature.returns.push(AbiParam::new(types::I64));

    let exits: Vec<u64>;
    let mut fbctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.seal_block(entry);
        let cpu = b.block_params(entry)[0];
        let mut t = Tr { b, cpu, vals: Vec::with_capacity(block.ops.len()) };

        for &op in &block.ops {
            let v = t.emit(op)?;
            t.vals.push(v);
        }
        for &(xreg, value) in &block.live_out {
            if xreg != 0 {
                let v = t.v(value);
                t.b.ins().store(MemFlags::trusted(), v, t.cpu, xreg_off(xreg));
            }
        }
        let cur = t.b.ins().load(types::I64, MemFlags::trusted(), t.cpu, instret_off());
        let new = t.b.ins().iadd_imm(cur, i64::from(block.instr_count));
        t.b.ins().store(MemFlags::trusted(), new, t.cpu, instret_off());

        let (next_pc, exit_val) = match block.terminator {
            Terminator::Jump { target_pc } => {
                let tp = t.b.ins().iconst(types::I64, target_pc as i64);
                let z = t.b.ins().iconst(types::I64, 0);
                exits = vec![target_pc];
                (tp, z)
            }
            Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => {
                let cc = cond_cc(cond)?;
                let (l, r) = (t.v(lhs), t.v(rhs));
                let taken = t.b.ins().icmp(cc, l, r);
                let tp = t.b.ins().iconst(types::I64, taken_pc as i64);
                let fp = t.b.ins().iconst(types::I64, fall_pc as i64);
                let pc = t.b.ins().select(taken, tp, fp);
                let ex = t.b.ins().uextend(types::I64, taken);
                exits = vec![fall_pc, taken_pc];
                (pc, ex)
            }
            Terminator::Indirect { .. } => return None,
        };
        t.b.ins().store(MemFlags::trusted(), next_pc, t.cpu, pc_off());
        t.b.ins().return_(&[exit_val]);
        t.b.finalize();
    }

    let mut ctrl = cranelift_codegen::control::ControlPlane::default();
    let compiled = ctx.compile(&*isa, &mut ctrl).ok()?;
    // Only self-contained bodies (no external relocations) can drop into
    // risky's ExecMem as-is.
    if !compiled.buffer.relocs().is_empty() {
        return None;
    }
    let bytes = compiled.code_buffer().to_vec();
    Some(crate::x86_64::wrap_linked_body(
        block.start_pc,
        block.end_pc,
        block.instr_count,
        &bytes,
        &exits,
        false,
    ))
}
