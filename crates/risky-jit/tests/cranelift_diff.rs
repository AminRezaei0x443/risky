//! M24 — differential test for the Cranelift tier-2 backend.
//! Only built with `--features cranelift` on x86_64.
#![cfg(all(feature = "cranelift", target_arch = "x86_64"))]

use risky_core::Cpu64;
use risky_jit::cranelift_backend::compile_ir_cranelift;
use risky_jit::ir::{Block, IrOp, Terminator, ValueId};
use risky_jit::x86_64::compile_ir;
use risky_jit::ExecMem;

fn mkblock(ops: Vec<IrOp>, live_out: Vec<(u8, ValueId)>) -> Block {
    Block {
        start_pc: 0x1000,
        end_pc: 0x1004,
        instr_count: ops.len() as u32,
        ops,
        live_out,
        terminator: Terminator::Jump { target_pc: 0x2000 },
    }
}

/// Run a Cranelift-compiled block against a Cpu64; return the xregs.
fn run_clif(block: &Block, xregs: [u64; 32]) -> [u64; 32] {
    let cb = compile_ir_cranelift(block).expect("cranelift should compile this block");
    let mut exec = ExecMem::alloc(cb.bytes.len()).unwrap();
    exec.write(&cb.bytes);
    exec.finalize();
    let f: extern "C" fn(*mut Cpu64, *mut u8) -> u64 =
        unsafe { std::mem::transmute::<*const u8, _>(exec.as_ptr()) };
    let mut cpu = Cpu64::new();
    cpu.xregs = xregs;
    let mut dummy = 0u8;
    f(&mut cpu as *mut Cpu64, &mut dummy);
    cpu.xregs
}

// RISC-V no-trap div/rem semantics (the oracle).
fn rv_div(a: i64, b: i64) -> i64 { if b == 0 { -1 } else if a == i64::MIN && b == -1 { i64::MIN } else { a.wrapping_div(b) } }
fn rv_rem(a: i64, b: i64) -> i64 { if b == 0 { a } else if a == i64::MIN && b == -1 { 0 } else { a.wrapping_rem(b) } }

#[test]
fn stack_slot_bails_on_div_but_cranelift_compiles() {
    // x3 = x1 / x2   (signed) — the coverage gap.
    let block = mkblock(
        vec![IrOp::ReadXreg(1), IrOp::ReadXreg(2), IrOp::Div(ValueId(0), ValueId(1))],
        vec![(3, ValueId(2))],
    );
    // The shipped stack-slot backend bails.
    assert!(compile_ir(&block).is_none(), "stack-slot compile_ir should bail on Div");
    // Cranelift compiles it and gets the right answer.
    let mut xr = [0u64; 32];
    xr[1] = 100u64;
    xr[2] = 7u64;
    let out = run_clif(&block, xr);
    assert_eq!(out[3] as i64, rv_div(100, 7));
}

#[test]
fn cranelift_div_rem_edge_cases_match_oracle() {
    // Cover div-by-zero and INT_MIN / -1 overflow across div/rem.
    let cases: &[(i64, i64)] = &[
        (100, 7), (0, 5), (5, 0), (i64::MIN, -1), (-20, 3), (20, -3), (-1, -1),
    ];
    // signed div
    let div = mkblock(
        vec![IrOp::ReadXreg(1), IrOp::ReadXreg(2), IrOp::Div(ValueId(0), ValueId(1))],
        vec![(3, ValueId(2))],
    );
    // signed rem
    let rem = mkblock(
        vec![IrOp::ReadXreg(1), IrOp::ReadXreg(2), IrOp::Rem(ValueId(0), ValueId(1))],
        vec![(3, ValueId(2))],
    );
    for &(a, b) in cases {
        let mut xr = [0u64; 32];
        xr[1] = a as u64;
        xr[2] = b as u64;
        assert_eq!(run_clif(&div, xr)[3] as i64, rv_div(a, b), "div {a}/{b}");
        assert_eq!(run_clif(&rem, xr)[3] as i64, rv_rem(a, b), "rem {a}%{b}");
    }
}

#[test]
fn cranelift_agrees_with_stack_slot_on_shared_alu() {
    // For a pure-ALU block BOTH backends support, results must match.
    let block = mkblock(
        vec![
            IrOp::ReadXreg(1),
            IrOp::ReadXreg(2),
            IrOp::Add(ValueId(0), ValueId(1)),  // v2 = x1 + x2
            IrOp::SllI(ValueId(2), 3),          // v3 = v2 << 3
            IrOp::Xor(ValueId(3), ValueId(0)),  // v4 = v3 ^ x1
        ],
        vec![(5, ValueId(4))],
    );
    // Both compile.
    let ss = compile_ir(&block).expect("stack-slot compiles ALU");
    let mut xr = [0u64; 32];
    xr[1] = 0x1234_5678;
    xr[2] = 0x9abc;

    // Run stack-slot.
    let mut exec = ExecMem::alloc(ss.bytes.len()).unwrap();
    exec.write(&ss.bytes);
    exec.finalize();
    let f: extern "C" fn(*mut Cpu64, *mut u8) -> u64 =
        unsafe { std::mem::transmute::<*const u8, _>(exec.as_ptr()) };
    let mut cpu = Cpu64::new();
    cpu.xregs = xr;
    let mut dummy = 0u8;
    f(&mut cpu as *mut Cpu64, &mut dummy);

    let clif_out = run_clif(&block, xr);
    assert_eq!(cpu.xregs[5], clif_out[5], "cranelift vs stack-slot on shared ALU");
    // And the hand-computed oracle.
    let expect = (((0x1234_5678u64 + 0x9abc) << 3) ^ 0x1234_5678u64) as u64;
    assert_eq!(clif_out[5], expect);
}
