//! M24.5 — trace JIT correctness. Only with `--features cranelift` on x86_64.
//!
//! Hand-builds a recorded hot loop (a memory-sum: `for k in 0..n { acc +=
//! mem[p]; p += 8; n -= 1 }`), compiles it, runs it against a real
//! `ContigArena`, and checks the result + exact architectural state against
//! a plain-Rust oracle — including the fast-window miss (fault side-exit).
#![cfg(all(feature = "cranelift", target_arch = "x86_64"))]

use risky_core::Cpu64;
use risky_jit::ExecMem;
use risky_jit::ir::Cond;
use risky_jit::trace::{
    RecordedRegion, RecordedTrace, RegionBlock, RegionTerm, TraceBlock, TraceTerm, compile_region,
    compile_trace,
};
use risky_memory::{ContigArena, Perm};

const HEAD: u64 = 0x1000;
const EXIT: u64 = 0x1014; // fall-through pc past the branch

// t0=x5 acc=a0=x10 p=a1=x11 n=a2=x12
fn sum_loop_trace() -> RecordedTrace {
    use risky_core::Instr::*;
    let body = vec![
        (
            0x1000,
            Ld {
                rd: 5,
                rs1: 11,
                imm: 0,
            },
            4,
        ),
        (
            0x1004,
            Add {
                rd: 10,
                rs1: 10,
                rs2: 5,
            },
            4,
        ),
        (
            0x1008,
            Addi {
                rd: 11,
                rs1: 11,
                imm: 8,
            },
            4,
        ),
        (
            0x100c,
            Addi {
                rd: 12,
                rs1: 12,
                imm: -1,
            },
            4,
        ),
    ];
    RecordedTrace {
        head_pc: HEAD,
        blocks: vec![TraceBlock {
            start_pc: HEAD,
            body,
            instr_count: 5,
            term: TraceTerm::Branch {
                cond: Cond::NE,
                rs1: 12,
                rs2: 0,
                taken_pc: HEAD,
                fall_pc: EXIT,
                recorded_taken: true,
            },
        }],
    }
}

fn run(tr: &RecordedTrace, arena: &mut ContigArena, cpu: &mut Cpu64) -> u64 {
    run_for(tr, arena, cpu, 1 << 16)
}

fn run_for(tr: &RecordedTrace, arena: &mut ContigArena, cpu: &mut Cpu64, iterations: u64) -> u64 {
    let cb = compile_trace(tr).expect("trace compiles");
    let mut exec = ExecMem::alloc(cb.bytes.len()).unwrap();
    exec.write(&cb.bytes);
    exec.finalize();
    let f: extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64 =
        unsafe { std::mem::transmute::<*const u8, _>(exec.as_ptr()) };
    f(&raw mut *cpu, &raw mut *arena, iterations)
}

fn run_region(
    region: &RecordedRegion,
    arena: &mut ContigArena,
    cpu: &mut Cpu64,
    iterations: u64,
) -> u64 {
    let compiled = compile_region(region).expect("region compiles");
    let mut exec = ExecMem::alloc(compiled.bytes.len()).unwrap();
    exec.write(&compiled.bytes);
    exec.finalize();
    let function: extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64 =
        unsafe { std::mem::transmute::<*const u8, _>(exec.as_ptr()) };
    function(&raw mut *cpu, &raw mut *arena, iterations)
}

#[test]
fn trace_memory_sum_matches_oracle() {
    let base = 0x10_000u64;
    let mut arena = ContigArena::new(base, 0x10_000);
    arena.map(base, 0x10_000, Perm::RW).unwrap();
    let n = 1000u64;
    let mut oracle = 0i64;
    for k in 0..n {
        let v = (k as i64).wrapping_mul(2_654_435_761).wrapping_sub(7);
        arena
            .write_bytes_unchecked(base + k * 8, &v.to_le_bytes())
            .unwrap();
        oracle = oracle.wrapping_add(v);
    }

    let mut cpu = Cpu64::new();
    cpu.pc = HEAD;
    cpu.xregs[10] = 0; // acc
    cpu.xregs[11] = base; // p
    cpu.xregs[12] = n; // count

    let code = run(&sum_loop_trace(), &mut arena, &mut cpu);
    assert_eq!(code, 3, "conditional guard exit is classified");
    assert_eq!(cpu.xregs[10] as i64, oracle, "accumulator");
    assert_eq!(cpu.xregs[12], 0, "count drained");
    assert_eq!(cpu.pc, EXIT, "resumes at the branch fall-through");
    assert_eq!(cpu.instret, 5 * n, "trace accounts instret exactly");
}

#[test]
fn trace_fast_window_miss_bails_precisely() {
    // Window only covers 100 elements, but the loop asks for 200 — the load
    // past the window must side-exit (STOP_UNSUPPORTED) at the faulting Ld,
    // with exact partial state so the interpreter can resume.
    let base = 0x20_000u64;
    let mut arena = ContigArena::new(base, 0x10_000);
    let win = 100u64;
    arena.map(base, (win * 8) as usize, Perm::RW).unwrap();
    let mut oracle = 0i64;
    for k in 0..win {
        let v = k as i64 + 1;
        arena
            .write_bytes_unchecked(base + k * 8, &v.to_le_bytes())
            .unwrap();
        oracle = oracle.wrapping_add(v);
    }

    let mut cpu = Cpu64::new();
    cpu.pc = HEAD;
    cpu.xregs[10] = 0;
    cpu.xregs[11] = base;
    cpu.xregs[12] = 200; // more than the window holds

    let code = run(&sum_loop_trace(), &mut arena, &mut cpu);
    assert_eq!(code, 1, "window miss returns STOP_UNSUPPORTED");
    // After `win` full iterations, acc == oracle, p advanced, count == 100,
    // and pc is parked on the faulting Ld so the interpreter re-runs it.
    assert_eq!(cpu.xregs[10] as i64, oracle, "partial accumulator");
    assert_eq!(
        cpu.xregs[11],
        base + win * 8,
        "p at first out-of-window addr"
    );
    assert_eq!(cpu.xregs[12], 200 - win, "count reflects completed iters");
    assert_eq!(cpu.pc, 0x1000, "parked on the faulting load");
    // Each completed iteration retired 5; the faulting iteration retired 0
    // before the Ld (it is the first instr in the block).
    assert_eq!(cpu.instret, 5 * win, "instret exact at the bail");
}

#[test]
fn trace_iteration_allowance_bounds_retirement_exactly() {
    let base = 0x30_000u64;
    let mut arena = ContigArena::new(base, 0x10_000);
    arena.map(base, 0x10_000, Perm::RW).unwrap();
    for k in 0..32u64 {
        arena
            .write_bytes_unchecked(base + k * 8, &k.to_le_bytes())
            .unwrap();
    }

    let mut cpu = Cpu64::new();
    cpu.pc = HEAD;
    cpu.xregs[11] = base;
    cpu.xregs[12] = 32;

    let code = run_for(&sum_loop_trace(), &mut arena, &mut cpu, 7);
    assert_eq!(code, 0, "iteration budget returns STOP_NEXT_BLOCK");
    assert_eq!(cpu.xregs[12], 25, "exactly seven iterations ran");
    assert_eq!(cpu.pc, HEAD, "budget exit resumes at trace head");
    assert_eq!(cpu.instret, 7 * 5, "retirement is bounded by allowance");
}

#[test]
fn multi_exit_region_keeps_both_alternating_paths_native() {
    use risky_core::Instr::{Addi, Xori};

    let region = RecordedRegion {
        head_pc: 0x1000,
        blocks: vec![
            RegionBlock {
                start_pc: 0x1000,
                body: vec![],
                instr_count: 1,
                term: RegionTerm::Branch {
                    cond: Cond::NE,
                    rs1: 5,
                    rs2: 0,
                    taken_pc: 0x1010,
                    fall_pc: 0x1004,
                },
            },
            RegionBlock {
                start_pc: 0x1004,
                body: vec![(
                    0x1004,
                    Addi {
                        rd: 10,
                        rs1: 10,
                        imm: 2,
                    },
                    4,
                )],
                instr_count: 2,
                term: RegionTerm::Jump {
                    target_pc: 0x1020,
                    link_reg: 0,
                    link_pc: 0x100c,
                },
            },
            RegionBlock {
                start_pc: 0x1010,
                body: vec![(
                    0x1010,
                    Addi {
                        rd: 10,
                        rs1: 10,
                        imm: 1,
                    },
                    4,
                )],
                instr_count: 2,
                term: RegionTerm::Jump {
                    target_pc: 0x1020,
                    link_reg: 0,
                    link_pc: 0x1018,
                },
            },
            RegionBlock {
                start_pc: 0x1020,
                body: vec![
                    (
                        0x1020,
                        Xori {
                            rd: 5,
                            rs1: 5,
                            imm: 1,
                        },
                        4,
                    ),
                    (
                        0x1024,
                        Addi {
                            rd: 12,
                            rs1: 12,
                            imm: -1,
                        },
                        4,
                    ),
                ],
                instr_count: 3,
                term: RegionTerm::Branch {
                    cond: Cond::NE,
                    rs1: 12,
                    rs2: 0,
                    taken_pc: 0x1000,
                    fall_pc: 0x102c,
                },
            },
        ],
    };
    let mut arena = ContigArena::new(0, 0x10_000);
    let mut cpu = Cpu64::new();
    cpu.pc = 0x1000;
    cpu.xregs[5] = 0;
    cpu.xregs[12] = 10;

    let code = run_region(&region, &mut arena, &mut cpu, 100);
    assert_eq!(code, 3, "final fall-through is a branch side exit");
    assert_eq!(cpu.xregs[10], 15, "both alternating arms stayed native");
    assert_eq!(cpu.xregs[12], 0);
    assert_eq!(cpu.pc, 0x102c);
    assert_eq!(cpu.instret, 60, "six instructions retire per iteration");
}
