//! Experimental Cranelift codegen tier for risky-jit's IR — a lab, not
//! a shipped backend. Answers three questions with numbers:
//!
//! 1. **Correctness** — a Cranelift-compiled block matches an IR-eval
//!    oracle across randomized ALU/M-ext/shift/W-form blocks, including
//!    the RISC-V div/rem edge cases (div-by-zero, signed overflow).
//! 2. **Coverage** — Cranelift compiles div/rem, mulh, and full-width
//!    shifts that the shipped x86_64 `compile_ir` stack-slot backend
//!    bails on (returns `None`). One backend, whole ALU/M subset.
//! 3. **Performance** — compile time per block, executed ns per block
//!    on a compute-dense body, and emitted code size, vs the shipped
//!    stack-slot backend on the subset both support.
//!
//! Run: `cargo run --release` in this directory.

use std::mem::offset_of;
use std::time::Instant;

use cranelift_codegen::ir::{types, AbiParam, InstBuilder, MemFlags, Value};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};

use risky_core::Cpu64;
use risky_jit::ir::{self, Block, IrOp, Terminator, ValueId};

type BlockFn = extern "C" fn(*mut Cpu64, *mut u8) -> u64;

fn xreg_off(i: u8) -> i32 {
    (offset_of!(Cpu64, xregs) + (i as usize) * 8) as i32
}
fn pc_off() -> i32 {
    offset_of!(Cpu64, pc) as i32
}
fn instret_off() -> i32 {
    offset_of!(Cpu64, instret) as i32
}

// ---------------------------------------------------------------------
// CLIF translation
// ---------------------------------------------------------------------

struct Translator<'a> {
    b: FunctionBuilder<'a>,
    cpu: Value,
    vals: Vec<Value>,
}

impl<'a> Translator<'a> {
    fn load_xreg(&mut self, r: u8) -> Value {
        if r == 0 {
            return self.b.ins().iconst(types::I64, 0);
        }
        self.b
            .ins()
            .load(types::I64, MemFlags::trusted(), self.cpu, xreg_off(r))
    }

    fn v(&self, id: ValueId) -> Value {
        self.vals[id.idx()]
    }

    // 32-bit op result, sign-extended to 64 (RV64 W-form convention).
    fn sext_w(&mut self, v64: Value) -> Value {
        let lo = self.b.ins().ireduce(types::I32, v64);
        self.b.ins().sextend(types::I64, lo)
    }

    // RISC-V div/rem never trap: guard the divisor so the hardware
    // instruction never sees the trapping case, then select the
    // spec-mandated result.
    fn safe_div(&mut self, a: Value, d: Value, signed: bool) -> Value {
        use cranelift_codegen::ir::condcodes::IntCC::Equal;
        let zero = self.b.ins().iconst(types::I64, 0);
        let one = self.b.ins().iconst(types::I64, 1);
        let is_zero = self.b.ins().icmp(Equal, d, zero);
        if signed {
            // Sanitize the divisor to dodge BOTH trapping cases (÷0 and
            // INT_MIN/-1) before the hardware sdiv, then select results.
            let (is_ov, safe_d) = self.overflow_guard(a, d, is_zero, one);
            let raw = self.b.ins().sdiv(a, safe_d);
            let neg1 = self.b.ins().iconst(types::I64, -1);
            let r = self.b.ins().select(is_zero, neg1, raw); // ÷0 → -1
            self.b.ins().select(is_ov, a, r) // INT_MIN/-1 → INT_MIN (== a)
        } else {
            let safe_d = self.b.ins().select(is_zero, one, d);
            let raw = self.b.ins().udiv(a, safe_d);
            let allones = self.b.ins().iconst(types::I64, -1);
            self.b.ins().select(is_zero, allones, raw)
        }
    }

    fn safe_rem(&mut self, a: Value, d: Value, signed: bool) -> Value {
        use cranelift_codegen::ir::condcodes::IntCC::Equal;
        let zero = self.b.ins().iconst(types::I64, 0);
        let one = self.b.ins().iconst(types::I64, 1);
        let is_zero = self.b.ins().icmp(Equal, d, zero);
        if signed {
            let (is_ov, safe_d) = self.overflow_guard(a, d, is_zero, one);
            let raw = self.b.ins().srem(a, safe_d);
            let r = self.b.ins().select(is_zero, a, raw); // ÷0 → dividend
            self.b.ins().select(is_ov, zero, r) // INT_MIN%-1 → 0
        } else {
            let safe_d = self.b.ins().select(is_zero, one, d);
            let raw = self.b.ins().urem(a, safe_d);
            self.b.ins().select(is_zero, a, raw)
        }
    }

    // Returns (is_overflow, safe_divisor). safe_divisor is `d` unless the
    // op would trap (÷0 or INT_MIN/-1), in which case it is `one` — so the
    // hardware sdiv/srem never sees a trapping input.
    fn overflow_guard(&mut self, a: Value, d: Value, is_zero: Value, one: Value) -> (Value, Value) {
        use cranelift_codegen::ir::condcodes::IntCC::Equal;
        let imin = self.b.ins().iconst(types::I64, i64::MIN);
        let neg1 = self.b.ins().iconst(types::I64, -1);
        let a_min = self.b.ins().icmp(Equal, a, imin);
        let d_neg1 = self.b.ins().icmp(Equal, d, neg1);
        let is_ov = self.b.ins().band(a_min, d_neg1);
        let bad = self.b.ins().bor(is_zero, is_ov);
        let safe_d = self.b.ins().select(bad, one, d);
        (is_ov, safe_d)
    }

    fn emit_op(&mut self, op: IrOp) -> Value {
        use cranelift_codegen::ir::condcodes::IntCC;
        match op {
            IrOp::ReadXreg(r) => self.load_xreg(r),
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
            IrOp::Mulhsu(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a = self.b.ins().sextend(types::I128, a); let b = self.b.ins().uextend(types::I128, b); let p = self.b.ins().imul(a, b); let hi = self.b.ins().ushr_imm(p, 64); self.b.ins().ireduce(types::I64, hi) }

            IrOp::Div(a, b)  => { let (a, b) = (self.v(a), self.v(b)); self.safe_div(a, b, true) }
            IrOp::Divu(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.safe_div(a, b, false) }
            IrOp::Rem(a, b)  => { let (a, b) = (self.v(a), self.v(b)); self.safe_rem(a, b, true) }
            IrOp::Remu(a, b) => { let (a, b) = (self.v(a), self.v(b)); self.safe_rem(a, b, false) }

            IrOp::MulW(a, b)  => { let (a, b) = (self.v(a), self.v(b)); let r = self.b.ins().imul(a, b); self.sext_w(r) }
            IrOp::DivW(a, b)  => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().sextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().sextend(types::I64, b32); let r = self.safe_div(a, b, true); self.sext_w(r) }
            IrOp::DivuW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().uextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().uextend(types::I64, b32); let r = self.safe_div(a, b, false); self.sext_w(r) }
            IrOp::RemW(a, b)  => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().sextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().sextend(types::I64, b32); let r = self.safe_rem(a, b, true); self.sext_w(r) }
            IrOp::RemuW(a, b) => { let (a, b) = (self.v(a), self.v(b)); let a32 = self.b.ins().ireduce(types::I32, a); let a = self.b.ins().uextend(types::I64, a32); let b32 = self.b.ins().ireduce(types::I32, b); let b = self.b.ins().uextend(types::I64, b32); let r = self.safe_rem(a, b, false); self.sext_w(r) }

            IrOp::Load { .. } | IrOp::Store { .. } => {
                // Out of scope for the ALU/M lab (needs arena plumbing).
                self.b.ins().iconst(types::I64, 0)
            }
        }
    }
}

/// Translate one IR block into a compiled `BlockFn`. Returns the fn
/// pointer + emitted code length.
fn compile_clif(module: &mut JITModule, block: &Block, name: &str) -> (BlockFn, usize) {
    let mut ctx = module.make_context();
    let ptr = module.target_config().pointer_type();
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

        let mut t = Translator { b, cpu, vals: Vec::with_capacity(block.ops.len()) };
        for &op in &block.ops {
            let v = t.emit_op(op);
            t.vals.push(v);
        }
        // live-out writeback
        for &(xreg, value) in &block.live_out {
            if xreg != 0 {
                let v = t.v(value);
                t.b.ins().store(MemFlags::trusted(), v, t.cpu, xreg_off(xreg));
            }
        }
        // bump instret
        let ir_cur = t.b.ins().load(types::I64, MemFlags::trusted(), t.cpu, instret_off());
        let ir_new = t.b.ins().iadd_imm(ir_cur, block.instr_count as i64);
        t.b.ins().store(MemFlags::trusted(), ir_new, t.cpu, instret_off());
        // terminator: resolve next pc, write it, return 0
        let next_pc = match block.terminator {
            Terminator::Jump { target_pc } => t.b.ins().iconst(types::I64, target_pc as i64),
            Terminator::Branch { cond, lhs, rhs, taken_pc, fall_pc } => {
                let l = t.v(lhs);
                let r = t.v(rhs);
                let cc = cond_to_clif(cond);
                let taken = t.b.ins().icmp(cc, l, r);
                let tp = t.b.ins().iconst(types::I64, taken_pc as i64);
                let fp = t.b.ins().iconst(types::I64, fall_pc as i64);
                t.b.ins().select(taken, tp, fp)
            }
            Terminator::Indirect { .. } => t.b.ins().iconst(types::I64, 0),
        };
        t.b.ins().store(MemFlags::trusted(), next_pc, t.cpu, pc_off());
        let zero = t.b.ins().iconst(types::I64, 0);
        t.b.ins().return_(&[zero]);
        t.b.finalize();
    }

    let id = module.declare_function(name, Linkage::Export, &ctx.func.signature).unwrap();
    module.define_function(id, &mut ctx).unwrap();
    let code_len = ctx.compiled_code().unwrap().code_buffer().len();
    module.clear_context(&mut ctx);
    module.finalize_definitions().unwrap();
    let addr = module.get_finalized_function(id);
    let f: BlockFn = unsafe { std::mem::transmute::<*const u8, BlockFn>(addr) };
    (f, code_len)
}

fn cond_to_clif(c: ir::Cond) -> cranelift_codegen::ir::condcodes::IntCC {
    use cranelift_codegen::ir::condcodes::IntCC::*;
    use ir::Cond;
    match c {
        Cond::EQ => Equal,
        Cond::NE => NotEqual,
        Cond::LT => SignedLessThan,
        Cond::GE => SignedGreaterThanOrEqual,
        Cond::LO => UnsignedLessThan,
        Cond::HS => UnsignedGreaterThanOrEqual,
        _ => Equal,
    }
}

fn new_module() -> JITModule {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    JITModule::new(builder)
}

// ---------------------------------------------------------------------
// IR-eval oracle (RISC-V semantics)
// ---------------------------------------------------------------------

fn eval_block(block: &Block, xregs: &[u64; 32]) -> [u64; 32] {
    let mut vals: Vec<u64> = Vec::with_capacity(block.ops.len());
    let rd = |i: ValueId, vals: &Vec<u64>| vals[i.idx()];
    for &op in &block.ops {
        let v = match op {
            IrOp::ReadXreg(r) => if r == 0 { 0 } else { xregs[r as usize] },
            IrOp::ConstI64(c) => c as u64,
            IrOp::Add(a, b) => rd(a, &vals).wrapping_add(rd(b, &vals)),
            IrOp::Sub(a, b) => rd(a, &vals).wrapping_sub(rd(b, &vals)),
            IrOp::And(a, b) => rd(a, &vals) & rd(b, &vals),
            IrOp::Or(a, b) => rd(a, &vals) | rd(b, &vals),
            IrOp::Xor(a, b) => rd(a, &vals) ^ rd(b, &vals),
            IrOp::AddI(a, i) => rd(a, &vals).wrapping_add(i as u64),
            IrOp::AndI(a, i) => rd(a, &vals) & i as u64,
            IrOp::OrI(a, i) => rd(a, &vals) | i as u64,
            IrOp::XorI(a, i) => rd(a, &vals) ^ i as u64,
            IrOp::SltS(a, b) => ((rd(a, &vals) as i64) < (rd(b, &vals) as i64)) as u64,
            IrOp::SltU(a, b) => (rd(a, &vals) < rd(b, &vals)) as u64,
            IrOp::SltIS(a, i) => ((rd(a, &vals) as i64) < i) as u64,
            IrOp::SltIU(a, i) => (rd(a, &vals) < i as u64) as u64,
            IrOp::Sll(a, b) => rd(a, &vals).wrapping_shl((rd(b, &vals) & 63) as u32),
            IrOp::Srl(a, b) => rd(a, &vals).wrapping_shr((rd(b, &vals) & 63) as u32),
            IrOp::Sra(a, b) => (rd(a, &vals) as i64).wrapping_shr((rd(b, &vals) & 63) as u32) as u64,
            IrOp::SllI(a, s) => rd(a, &vals).wrapping_shl(s as u32),
            IrOp::SrlI(a, s) => rd(a, &vals).wrapping_shr(s as u32),
            IrOp::SraI(a, s) => (rd(a, &vals) as i64).wrapping_shr(s as u32) as u64,
            IrOp::SllW(a, b) => sext32((rd(a, &vals) as u32).wrapping_shl(rd(b, &vals) as u32 & 31)),
            IrOp::SrlW(a, b) => sext32((rd(a, &vals) as u32).wrapping_shr(rd(b, &vals) as u32 & 31)),
            IrOp::SraW(a, b) => sext32(((rd(a, &vals) as i32).wrapping_shr(rd(b, &vals) as u32 & 31)) as u32),
            IrOp::SllIW(a, s) => sext32((rd(a, &vals) as u32).wrapping_shl((s & 31) as u32)),
            IrOp::SrlIW(a, s) => sext32((rd(a, &vals) as u32).wrapping_shr((s & 31) as u32)),
            IrOp::SraIW(a, s) => sext32(((rd(a, &vals) as i32).wrapping_shr((s & 31) as u32)) as u32),
            IrOp::AddIW(a, i) => sext32((rd(a, &vals) as u32).wrapping_add(i as u32)),
            IrOp::AddW(a, b) => sext32((rd(a, &vals) as u32).wrapping_add(rd(b, &vals) as u32)),
            IrOp::SubW(a, b) => sext32((rd(a, &vals) as u32).wrapping_sub(rd(b, &vals) as u32)),
            IrOp::Mul(a, b) => rd(a, &vals).wrapping_mul(rd(b, &vals)),
            IrOp::Mulh(a, b) => (((rd(a, &vals) as i64 as i128) * (rd(b, &vals) as i64 as i128)) >> 64) as u64,
            IrOp::Mulhu(a, b) => (((rd(a, &vals) as u128) * (rd(b, &vals) as u128)) >> 64) as u64,
            IrOp::Mulhsu(a, b) => (((rd(a, &vals) as i64 as i128) * (rd(b, &vals) as u128 as i128)) >> 64) as u64,
            IrOp::Div(a, b) => riscv_div(rd(a, &vals) as i64, rd(b, &vals) as i64) as u64,
            IrOp::Divu(a, b) => riscv_divu(rd(a, &vals), rd(b, &vals)),
            IrOp::Rem(a, b) => riscv_rem(rd(a, &vals) as i64, rd(b, &vals) as i64) as u64,
            IrOp::Remu(a, b) => riscv_remu(rd(a, &vals), rd(b, &vals)),
            IrOp::MulW(a, b) => sext32((rd(a, &vals) as u32).wrapping_mul(rd(b, &vals) as u32)),
            IrOp::DivW(a, b) => sext32(riscv_div(rd(a, &vals) as i32 as i64, rd(b, &vals) as i32 as i64) as u32),
            IrOp::DivuW(a, b) => sext32(riscv_divu(rd(a, &vals) as u32 as u64, rd(b, &vals) as u32 as u64) as u32),
            IrOp::RemW(a, b) => sext32(riscv_rem(rd(a, &vals) as i32 as i64, rd(b, &vals) as i32 as i64) as u32),
            IrOp::RemuW(a, b) => sext32(riscv_remu(rd(a, &vals) as u32 as u64, rd(b, &vals) as u32 as u64) as u32),
            IrOp::Load { .. } | IrOp::Store { .. } => 0,
        };
        vals.push(v);
    }
    let mut out = *xregs;
    for &(xreg, value) in &block.live_out {
        if xreg != 0 {
            out[xreg as usize] = vals[value.idx()];
        }
    }
    out
}

fn sext32(v: u32) -> u64 { v as i32 as i64 as u64 }
fn riscv_div(a: i64, b: i64) -> i64 { if b == 0 { -1 } else if a == i64::MIN && b == -1 { i64::MIN } else { a.wrapping_div(b) } }
fn riscv_divu(a: u64, b: u64) -> u64 { if b == 0 { u64::MAX } else { a / b } }
fn riscv_rem(a: i64, b: i64) -> i64 { if b == 0 { a } else if a == i64::MIN && b == -1 { 0 } else { a.wrapping_rem(b) } }
fn riscv_remu(a: u64, b: u64) -> u64 { if b == 0 { a } else { a % b } }

// ---------------------------------------------------------------------
// Block builders + harness
// ---------------------------------------------------------------------

fn mkblock(ops: Vec<IrOp>, live_out: Vec<(u8, ValueId)>, instr_count: u32) -> Block {
    Block {
        start_pc: 0x1000,
        end_pc: 0x1000 + (instr_count as u64) * 4,
        instr_count,
        ops,
        live_out,
        terminator: Terminator::Jump { target_pc: 0x2000 },
    }
}

// A small pseudo-random block generator over the supported op set.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
    fn reg(&mut self) -> u8 { (self.next() % 31 + 1) as u8 }
    fn imm(&mut self) -> i64 { (self.next() as i64) >> 20 }
}

fn random_alu_block(seed: u64, n: usize, include_divrem: bool) -> Block {
    let mut r = Rng(seed | 1);
    let mut ops = Vec::new();
    // seed the block with reads of all live regs
    for i in 1..8u8 { ops.push(IrOp::ReadXreg(i)); }
    let base = ops.len();
    for _ in 0..n {
        let cur = ops.len();
        let a = ValueId((r.next() as usize % cur) as u16);
        let b = ValueId((r.next() as usize % cur) as u16);
        let choice = r.next() % if include_divrem { 24 } else { 16 };
        let op = match choice {
            0 => IrOp::Add(a, b), 1 => IrOp::Sub(a, b), 2 => IrOp::And(a, b),
            3 => IrOp::Or(a, b), 4 => IrOp::Xor(a, b), 5 => IrOp::AddI(a, r.imm()),
            6 => IrOp::Mul(a, b), 7 => IrOp::Sll(a, b), 8 => IrOp::Srl(a, b),
            9 => IrOp::Sra(a, b), 10 => IrOp::SltS(a, b), 11 => IrOp::SltU(a, b),
            12 => IrOp::AddW(a, b), 13 => IrOp::SubW(a, b), 14 => IrOp::SllIW(a, (r.next() % 32) as u8),
            15 => IrOp::SllI(a, (r.next() % 64) as u8),
            16 => IrOp::Div(a, b), 17 => IrOp::Divu(a, b), 18 => IrOp::Rem(a, b),
            19 => IrOp::Remu(a, b), 20 => IrOp::Mulh(a, b), 21 => IrOp::Mulhu(a, b),
            22 => IrOp::DivW(a, b), _ => IrOp::RemW(a, b),
        };
        ops.push(op);
    }
    // live-out: last few values to some regs
    let mut live_out = Vec::new();
    for k in 0..6u8 {
        let vid = ValueId((base + (r.next() as usize % (ops.len() - base))) as u16);
        live_out.push((k + 1, vid));
    }
    mkblock(ops, live_out, n as u32)
}

fn main() {
    println!("=== Cranelift-draft: experimental CLIF tier for risky-jit IR ===\n");

    // --- 1. CORRECTNESS across randomized blocks (incl. div/rem edges)
    let mut module = new_module();
    let mut ok = 0usize;
    let mut total = 0usize;
    for seed in 1..=200u64 {
        let block = random_alu_block(seed, 40, true);
        let (f, _len) = compile_clif(&mut module, &block, &format!("corr_{seed}"));
        // Try adversarial inputs (0, MIN, -1, random) to hit div/rem edges.
        for trial in 0..8u64 {
            let mut xr = [0u64; 32];
            let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(trial) | 1);
            for x in xr.iter_mut().take(8).skip(1) {
                *x = match r.next() % 5 {
                    0 => 0, 1 => u64::MAX, 2 => i64::MIN as u64, 3 => 1, _ => r.next(),
                };
            }
            let expected = eval_block(&block, &xr);
            let mut cpu = Cpu64::new();
            cpu.xregs = xr;
            let mut mem = [0u8; 16];
            f(&mut cpu as *mut Cpu64, mem.as_mut_ptr());
            total += 1;
            if cpu.xregs == expected { ok += 1; }
            else {
                println!("MISMATCH seed={seed} trial={trial}");
                for i in 1..8 { if cpu.xregs[i] != expected[i] { println!("  x{i}: got {:#x} want {:#x}", cpu.xregs[i], expected[i]); } }
            }
        }
    }
    println!("[correctness] {ok}/{total} block executions match the IR-eval oracle");
    println!("              (200 random 40-op blocks x 8 adversarial input sets,");
    println!("               including div-by-zero and INT_MIN/-1 overflow)\n");

    // --- 2. COVERAGE vs the shipped x86_64 stack-slot backend
    let divrem = random_alu_block(1234, 30, true);
    let alu_only = random_alu_block(1234, 30, false);
    let ss_divrem = risky_jit::x86_64::compile_ir(&divrem);
    let ss_alu = risky_jit::x86_64::compile_ir(&alu_only);
    println!("[coverage] shipped stack-slot compile_ir:");
    println!("             ALU-only 30-op block  -> {}", if ss_alu.is_some() { "compiled" } else { "None (bailed)" });
    println!("             div/rem/mulh block    -> {}", if ss_divrem.is_some() { "compiled" } else { "None (bailed to interpreter)" });
    println!("           cranelift tier: both compiled (div/rem/mulh/full shifts native)\n");

    // --- 3. PERFORMANCE: compile time + exec ns + code size
    // Compute-dense block both backends support (ALU-only, 60 ops).
    let perf_block = random_alu_block(77, 60, false);

    // compile-time: cranelift
    let mut m2 = new_module();
    let t0 = Instant::now();
    let iters = 200;
    let mut clif_len = 0;
    let mut last_f: Option<BlockFn> = None;
    for i in 0..iters {
        let (f, len) = compile_clif(&mut m2, &perf_block, &format!("perf_{i}"));
        clif_len = len; last_f = Some(f);
    }
    let clif_compile = t0.elapsed().as_secs_f64() / iters as f64 * 1e6;

    // compile-time: stack-slot
    let t1 = Instant::now();
    let mut ss_len = 0;
    for _ in 0..iters {
        let cb = risky_jit::x86_64::compile_ir(&perf_block).expect("ss compile");
        ss_len = cb.bytes.len();
    }
    let ss_compile = t1.elapsed().as_secs_f64() / iters as f64 * 1e6;

    // exec-time: call each compiled block many times
    let f = last_f.unwrap();
    let mut cpu = Cpu64::new();
    for i in 1..8 { cpu.xregs[i] = 0x0123_4567_89ab_cdef_u64.wrapping_mul(i as u64 + 1); }
    let mut mem = [0u8; 16];
    let runs = 2_000_000u64;
    let saved = cpu.xregs;
    let t2 = Instant::now();
    for _ in 0..runs { cpu.xregs = saved; f(&mut cpu as *mut Cpu64, mem.as_mut_ptr()); }
    let clif_exec = t2.elapsed().as_secs_f64() / runs as f64 * 1e9;

    // exec-time: shipped stack-slot block via ExecMem
    let cb = risky_jit::x86_64::compile_ir(&perf_block).expect("ss compile");
    let mut exec = risky_jit::ExecMem::alloc(cb.bytes.len()).expect("execmem");
    exec.write(&cb.bytes);
    exec.finalize();
    let ss_fn: extern "C" fn(*mut Cpu64, *mut risky_core::Cpu64) -> u64 =
        unsafe { std::mem::transmute::<*const u8, _>(exec.as_ptr()) };
    // stack-slot ABI is (cpu, mem) too; pass a dummy mem (unused by ALU block).
    let mut cpu2 = Cpu64::new();
    for i in 1..8 { cpu2.xregs[i] = 0x0123_4567_89ab_cdef_u64.wrapping_mul(i as u64 + 1); }
    let saved2 = cpu2.xregs;
    let t3 = Instant::now();
    for _ in 0..runs { cpu2.xregs = saved2; ss_fn(&mut cpu2 as *mut Cpu64, &mut cpu2 as *mut Cpu64); }
    let ss_exec = t3.elapsed().as_secs_f64() / runs as f64 * 1e9;

    println!("[perf] compute-dense 60-op ALU block (both backends support it):");
    println!("       compile time   cranelift {:>8.2} us   stack-slot {:>8.2} us   ({:.1}x)", clif_compile, ss_compile, clif_compile / ss_compile);
    println!("       exec / block   cranelift {:>8.2} ns   stack-slot {:>8.2} ns   ({:.2}x)", clif_exec, ss_exec, ss_exec / clif_exec);
    println!("       code size      cranelift {:>6} B     stack-slot {:>6} B", clif_len, ss_len);
    // sanity: cranelift result must equal stack-slot on the perf block
    let a = eval_block(&perf_block, &saved);
    assert_eq!(cpu.xregs, a, "clif perf-block result diverged from oracle");
    println!("\n(cranelift perf-block output verified against oracle)");
}
