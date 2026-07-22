//! M24 — experimental Cranelift optimizing tier (feature `cranelift`).
//!
//! Translates risky's per-block IR ([`crate::ir::Block`]) through
//! Cranelift instead of the hand-written stack-slot emitter. Two wins
//! over the baseline x86_64 `compile_ir` (measured in
//! `docs/bench/cranelift-draft.md` and `-cranelift-tier.md`):
//!
//! - **Coverage** — compiles the `Div`/`Rem`/`Mulh*` (and full-width
//!   shift) IR shapes the stack-slot backend bails on (`compile_ir`
//!   returns `None` for them).
//! - **Quality** — register-allocates instead of spilling every SSA
//!   value; ~4× faster exec, ~8× smaller code.
//!
//! Cost: ~140× slower compile, so this is a **tier-2** promoted for hot
//! blocks, never the cold-start default (see `docs/roadmap-m22-m24.md`
//! M24). This module produces raw machine-code bytes in risky's own
//! [`CompiledBlock`] shape (returning to the runtime at block end — no
//! inline block-linking yet; linked exits + helper relocation are the
//! documented follow-up).

use std::mem::offset_of;
use std::sync::atomic::{AtomicU64, Ordering};

use cranelift_codegen::ir::{condcodes::IntCC, types, AbiParam, InstBuilder, MemFlags, Value};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use risky_core::Cpu64;

use crate::ir::{self, Block, IrOp, Terminator, ValueId};
use crate::x86_64::CompiledBlock;

/// Coverage counters (M24 measurement): how many IR blocks the JIT
/// lowered, and how many the cranelift tier compiled (the rest bail to
/// the stack-slot backend — memory-op / indirect / unsupported shapes).
static BLOCKS_SEEN: AtomicU64 = AtomicU64::new(0);
static BLOCKS_HIT: AtomicU64 = AtomicU64::new(0);

/// Record that an IR block reached the cranelift tier.
pub fn note_block() {
    BLOCKS_SEEN.fetch_add(1, Ordering::Relaxed);
}
/// Record that the cranelift tier compiled a block.
pub fn note_hit() {
    BLOCKS_HIT.fetch_add(1, Ordering::Relaxed);
}
/// `(compiled_by_cranelift, total_seen)` since process start.
#[must_use]
pub fn coverage() -> (u64, u64) {
    (BLOCKS_HIT.load(Ordering::Relaxed), BLOCKS_SEEN.load(Ordering::Relaxed))
}

fn xreg_off(i: u8) -> i32 {
    (offset_of!(Cpu64, xregs) + (i as usize) * 8) as i32
}
fn pc_off() -> i32 {
    offset_of!(Cpu64, pc) as i32
}
fn instret_off() -> i32 {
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

fn host_isa() -> cranelift_codegen::isa::OwnedTargetIsa {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").unwrap();
    cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap()
}

fn cond_cc(c: ir::Cond) -> Option<IntCC> {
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

/// Compile an IR block through Cranelift into a terminating
/// [`CompiledBlock`] (returns `STOP_NEXT_BLOCK` at block end). Returns
/// `None` for shapes not yet handled (memory ops, indirect terminator).
///
/// The emitted function is `extern "C" fn(*mut Cpu64, *mut M) -> u64`
/// with the SysV ABI risky's blocks use.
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
            match t.emit(op) {
                Some(v) => t.vals.push(v),
                None => return None,
            }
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

        let next_pc = match block.terminator {
            Terminator::Jump { target_pc } => t.b.ins().iconst(types::I64, target_pc as i64),
            Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => {
                let cc = cond_cc(cond)?;
                let (l, r) = (t.v(lhs), t.v(rhs));
                let taken = t.b.ins().icmp(cc, l, r);
                let tp = t.b.ins().iconst(types::I64, taken_pc as i64);
                let fp = t.b.ins().iconst(types::I64, fall_pc as i64);
                t.b.ins().select(taken, tp, fp)
            }
            Terminator::Indirect { .. } => return None,
        };
        t.b.ins().store(MemFlags::trusted(), next_pc, t.cpu, pc_off());
        let zero = t.b.ins().iconst(types::I64, 0); // STOP_NEXT_BLOCK
        t.b.ins().return_(&[zero]);
        t.b.finalize();
    }

    let mut ctrl = cranelift_codegen::control::ControlPlane::default();
    let compiled = ctx.compile(&*isa, &mut ctrl).ok()?;
    // Only self-contained blocks (no external relocations) can drop into
    // risky's ExecMem as-is; block-linking/helper relocation is future work.
    if !compiled.buffer.relocs().is_empty() {
        return None;
    }
    let bytes = compiled.code_buffer().to_vec();
    Some(CompiledBlock {
        start_pc: block.start_pc,
        end_pc: block.end_pc,
        bytes,
        instr_count: block.instr_count,
        link_sites: Vec::new(),
    })
}
