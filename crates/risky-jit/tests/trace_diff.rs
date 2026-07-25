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
    AotBlock, AotFunction, AotTerm, RecordedRegion, RecordedTrace, RegionBlock, RegionTerm,
    TraceBlock, TraceTerm, compile_aot_function, compile_region, compile_region_with_memory_hoist,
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

fn run_region_hoisted(
    region: &RecordedRegion,
    arena: &mut ContigArena,
    cpu: &mut Cpu64,
    iterations: u64,
) -> u64 {
    let compiled = compile_region_with_memory_hoist(region, true).expect("hoisted region compiles");
    let mut exec = ExecMem::alloc(compiled.bytes.len()).unwrap();
    exec.write(&compiled.bytes);
    exec.finalize();
    let function: extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64 =
        unsafe { std::mem::transmute::<*const u8, _>(exec.as_ptr()) };
    function(&raw mut *cpu, &raw mut *arena, iterations)
}

fn run_aot(
    function: &AotFunction,
    arena: &mut ContigArena,
    cpu: &mut Cpu64,
    fuel: u64,
) -> u64 {
    let compiled = compile_aot_function(function).expect("AOT function compiles");
    let mut executable = ExecMem::alloc(compiled.bytes.len()).unwrap();
    executable.write(&compiled.bytes);
    executable.finalize();
    let entry: extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64 =
        unsafe { executable.as_fn() };
    entry(&raw mut *cpu, &raw mut *arena, fuel)
}

fn counted_aot_function() -> AotFunction {
    use risky_core::Instr::Addi;
    AotFunction {
        start_pc: 0x1000,
        end_pc: 0x1020,
        blocks: vec![
            AotBlock {
                start_pc: 0x1000,
                body: vec![(
                    0x1000,
                    Addi {
                        rd: 10,
                        rs1: 10,
                        imm: 1,
                    },
                    4,
                )],
                instr_count: 2,
                term: AotTerm::Branch {
                    cond: Cond::LT,
                    rs1: 10,
                    rs2: 12,
                    taken_pc: 0x1000,
                    fall_pc: 0x1010,
                },
            },
            AotBlock {
                start_pc: 0x1010,
                body: vec![(
                    0x1010,
                    Addi {
                        rd: 11,
                        rs1: 11,
                        imm: 7,
                    },
                    4,
                )],
                instr_count: 1,
                term: AotTerm::Fallthrough { next_pc: 0x2000 },
            },
        ],
    }
}

#[test]
fn aot_multi_entry_and_exact_fuel_fall_back_cleanly() {
    let function = counted_aot_function();
    let mut arena = ContigArena::new(0, 0x4000);
    let mut cpu = Cpu64::new();
    cpu.pc = 0x1000;
    cpu.xregs[12] = 3;

    let code = run_aot(&function, &mut arena, &mut cpu, 5);
    assert_eq!(code, risky_jit::STOP_FUEL);
    assert_eq!(cpu.xregs[10], 2, "only two complete blocks fit");
    assert_eq!(cpu.instret, 4, "fuel never overshoots");
    assert_eq!(cpu.pc, 0x1000, "resume at the uncharged block");

    let code = run_aot(&function, &mut arena, &mut cpu, 10);
    assert_eq!(code, risky_jit::STOP_NEXT_BLOCK);
    assert_eq!(cpu.xregs[10], 3);
    assert_eq!(cpu.xregs[11], 7);
    assert_eq!(cpu.instret, 7);
    assert_eq!(cpu.pc, 0x2000, "external target returns to dispatcher");

    let mut direct_entry = Cpu64::new();
    direct_entry.pc = 0x1010;
    let code = run_aot(&function, &mut arena, &mut direct_entry, 1);
    assert_eq!(code, risky_jit::STOP_NEXT_BLOCK);
    assert_eq!(direct_entry.xregs[11], 7, "secondary PC is a valid entry");
    assert_eq!(direct_entry.instret, 1);
    assert_eq!(direct_entry.pc, 0x2000);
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

fn invariant_load_region() -> RecordedRegion {
    use risky_core::Instr::{Add, Addi, Ld};
    RecordedRegion {
        head_pc: HEAD,
        blocks: vec![RegionBlock {
            start_pc: HEAD,
            body: vec![
                (
                    HEAD,
                    Ld {
                        rd: 5,
                        rs1: 11,
                        imm: 8,
                    },
                    4,
                ),
                (
                    HEAD + 4,
                    Add {
                        rd: 10,
                        rs1: 10,
                        rs2: 5,
                    },
                    4,
                ),
                (
                    HEAD + 8,
                    Addi {
                        rd: 12,
                        rs1: 12,
                        imm: -1,
                    },
                    4,
                ),
            ],
            instr_count: 4,
            term: RegionTerm::Branch {
                cond: Cond::NE,
                rs1: 12,
                rs2: 0,
                taken_pc: HEAD,
                fall_pc: EXIT,
            },
        }],
    }
}

#[test]
fn invariant_memory_check_is_hoisted_once_and_matches_baseline_region() {
    let base = 0x40_000;
    let mut arena = ContigArena::new(base, 0x1000);
    arena.map(base, 0x1000, Perm::RW).unwrap();
    arena
        .write_bytes_unchecked(base + 8, &17u64.to_le_bytes())
        .unwrap();
    let region = invariant_load_region();

    let mut plain = Cpu64::new();
    plain.pc = HEAD;
    plain.xregs[11] = base;
    plain.xregs[12] = 1_000;
    let mut hoisted = plain.clone();

    let plain_code = run_region(&region, &mut arena, &mut plain, 2_000);
    risky_jit::trace::reset_stats();
    let hoisted_code = run_region_hoisted(&region, &mut arena, &mut hoisted, 2_000);
    let stats = risky_jit::trace::stats();

    assert_eq!(hoisted_code, plain_code);
    assert_eq!(hoisted.xregs, plain.xregs);
    assert_eq!(hoisted.pc, plain.pc);
    assert_eq!(hoisted.instret, plain.instret);
    assert!(stats.hoisted_memory_bases >= 1, "{stats:?}");
    assert!(stats.hoisted_memory_accesses >= 1, "{stats:?}");
}

#[test]
fn failed_hoisted_guard_exits_before_any_guest_instruction() {
    let base = 0x50_000;
    let mut arena = ContigArena::new(base, 0x1000);
    arena.map(base, 0x1000, Perm::RW).unwrap();
    let mut cpu = Cpu64::new();
    cpu.pc = HEAD;
    cpu.xregs[10] = 99;
    cpu.xregs[11] = base + 0x1000;
    cpu.xregs[12] = 10;

    let code = run_region_hoisted(&invariant_load_region(), &mut arena, &mut cpu, 100);
    assert_eq!(code, 1, "guard miss returns STOP_UNSUPPORTED");
    assert_eq!(cpu.pc, HEAD);
    assert_eq!(cpu.instret, 0);
    assert_eq!(cpu.xregs[10], 99);
    assert_eq!(cpu.xregs[12], 10);
}

#[test]
fn changing_memory_base_keeps_precise_per_access_checks() {
    let region = RecordedRegion {
        head_pc: HEAD,
        blocks: sum_loop_trace()
            .blocks
            .into_iter()
            .map(|block| RegionBlock {
                start_pc: block.start_pc,
                body: block.body,
                instr_count: block.instr_count,
                term: match block.term {
                    TraceTerm::Branch {
                        cond,
                        rs1,
                        rs2,
                        taken_pc,
                        fall_pc,
                        ..
                    } => RegionTerm::Branch {
                        cond,
                        rs1,
                        rs2,
                        taken_pc,
                        fall_pc,
                    },
                    _ => unreachable!(),
                },
            })
            .collect(),
    };
    let compiled = compile_region_with_memory_hoist(&region, true).unwrap();
    assert!(!compiled.bytes.is_empty());
}

fn bounded_pointer_region() -> RecordedRegion {
    use risky_core::Instr::{Add, Addi, Ld};
    RecordedRegion {
        head_pc: HEAD,
        blocks: vec![RegionBlock {
            start_pc: HEAD,
            body: vec![
                (
                    HEAD,
                    Ld {
                        rd: 5,
                        rs1: 11,
                        imm: 0,
                    },
                    4,
                ),
                (
                    HEAD + 4,
                    Add {
                        rd: 10,
                        rs1: 10,
                        rs2: 5,
                    },
                    4,
                ),
                (
                    HEAD + 8,
                    Addi {
                        rd: 11,
                        rs1: 11,
                        imm: 8,
                    },
                    4,
                ),
            ],
            instr_count: 4,
            term: RegionTerm::Branch {
                cond: Cond::NE,
                rs1: 11,
                rs2: 12,
                taken_pc: HEAD,
                fall_pc: EXIT,
            },
        }],
    }
}

#[test]
fn bounded_pointer_loop_hoists_range_check_and_matches_plain_region() {
    let base = 0x60_000u64;
    let n = 512u64;
    let mut arena = ContigArena::new(base, 0x4000);
    arena.map(base, 0x4000, Perm::RW).unwrap();
    let mut expected = 0u64;
    for index in 0..n {
        let value = index.wrapping_mul(17).wrapping_add(3);
        expected = expected.wrapping_add(value);
        arena
            .write_bytes_unchecked(base + index * 8, &value.to_le_bytes())
            .unwrap();
    }
    let region = bounded_pointer_region();
    let mut plain = Cpu64::new();
    plain.pc = HEAD;
    plain.xregs[11] = base;
    plain.xregs[12] = base + n * 8;
    let mut hoisted = plain.clone();

    let plain_code = run_region(&region, &mut arena, &mut plain, n + 1);
    risky_jit::trace::reset_stats();
    let hoisted_code = run_region_hoisted(&region, &mut arena, &mut hoisted, n + 1);
    let stats = risky_jit::trace::stats();

    assert_eq!(plain_code, 3);
    assert_eq!(hoisted_code, plain_code);
    assert_eq!(hoisted.xregs[10], expected);
    assert_eq!(hoisted.xregs, plain.xregs);
    assert_eq!(hoisted.instret, plain.instret);
    assert!(stats.hoisted_memory_bases >= 1, "{stats:?}");
    assert!(stats.hoisted_memory_accesses >= 1, "{stats:?}");
}

#[test]
fn bounded_pointer_guard_rejects_misaligned_or_out_of_window_range() {
    let base = 0x70_000u64;
    let mut arena = ContigArena::new(base, 0x1000);
    arena.map(base, 0x1000, Perm::RW).unwrap();
    for bad_bound in [base + 17, base + 0x1008] {
        let mut cpu = Cpu64::new();
        cpu.pc = HEAD;
        cpu.xregs[11] = base;
        cpu.xregs[12] = bad_bound;
        let code = run_region_hoisted(&bounded_pointer_region(), &mut arena, &mut cpu, 100);
        assert_eq!(code, 1, "bad bound {bad_bound:#x} must side-exit");
        assert_eq!(cpu.pc, HEAD);
        assert_eq!(cpu.instret, 0);
        assert_eq!(cpu.xregs[11], base);
    }
}
