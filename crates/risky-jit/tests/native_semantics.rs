//! Native-code regression tests that compile and run real guest blocks on
//! the host backend (x86-64 or AArch64) and compare the outcome with the
//! interpreter's architectural result.
//!
//! Blocks that end in `ecall` take the direct emitter on both hosts. Blocks
//! that end in a branch take the IR path on AArch64 when the body lowers.
#![cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]

use risky_core::{Cpu64, Perm, Predecoded, PredecodedRegion, Reservation, Trap};
use risky_jit::{BackendKind, ExecMem, STOP_FAULT, STOP_NEXT_BLOCK, STOP_UNSUPPORTED, compile_block_for};
use risky_memory::{ContigArena, SparsePages};

const CODE_PC: u64 = 0x1000;
const DATA: u64 = 0x10000;

// ---- RV64 encoders

fn i_type(op: u32, f3: u32, rd: u32, rs1: u32, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}
fn s_type(f3: u32, rs1: u32, rs2: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    (((imm >> 5) & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | ((imm & 0x1f) << 7) | 0x23
}
fn r_type(op: u32, f3: u32, f7: u32, rd: u32, rs1: u32, rs2: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}
fn addi(rd: u32, rs1: u32, imm: i32) -> u32 { i_type(0x13, 0, rd, rs1, imm) }
fn lw(rd: u32, rs1: u32, imm: i32) -> u32 { i_type(0x03, 2, rd, rs1, imm) }
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 { i_type(0x03, 3, rd, rs1, imm) }
fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 { i_type(0x03, 4, rd, rs1, imm) }
fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 { s_type(0, rs1, rs2, imm) }
fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 { s_type(2, rs1, rs2, imm) }
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 { s_type(3, rs1, rs2, imm) }
#[cfg(target_arch = "aarch64")]
fn divw(rd: u32, rs1: u32, rs2: u32) -> u32 { r_type(0x3b, 4, 1, rd, rs1, rs2) }
#[cfg(target_arch = "aarch64")]
fn divuw(rd: u32, rs1: u32, rs2: u32) -> u32 { r_type(0x3b, 5, 1, rd, rs1, rs2) }
#[cfg(target_arch = "aarch64")]
fn remw(rd: u32, rs1: u32, rs2: u32) -> u32 { r_type(0x3b, 6, 1, rd, rs1, rs2) }
#[cfg(target_arch = "aarch64")]
fn remuw(rd: u32, rs1: u32, rs2: u32) -> u32 { r_type(0x3b, 7, 1, rd, rs1, rs2) }
fn lr_w(rd: u32, rs1: u32) -> u32 { r_type(0x2f, 2, 0b0001000, rd, rs1, 0) }
fn sc_w(rd: u32, rs2: u32, rs1: u32) -> u32 { r_type(0x2f, 2, 0b0001100, rd, rs1, rs2) }
fn amoadd_w(rd: u32, rs2: u32, rs1: u32) -> u32 { r_type(0x2f, 2, 0, rd, rs1, rs2) }
/// `csrrs rd, instret, x0` (`rdinstret rd`).
fn rdinstret(rd: u32) -> u32 { i_type(0x73, 2, rd, 0, 0xc02) }
const ECALL: u32 = 0x0000_0073;
/// `beq x0, x0, +8`: always-taken branch, so the block has a terminator.
const BEQ_ALWAYS_8: u32 = 0x0000_0463;

/// Compile `code` at [`CODE_PC`] for `backend`, run it once natively, and
/// return the stop code.
fn run<M>(code: &[u32], backend: BackendKind, cpu: &mut Cpu64, mem: &mut M) -> u64 {
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut predecoded = Predecoded::new();
    predecoded.push_region(PredecodedRegion::from_bytes(CODE_PC, &bytes));
    let block = compile_block_for(&predecoded, CODE_PC, backend).expect("block compiles");
    let mut exec = ExecMem::alloc(block.bytes.len()).unwrap();
    exec.write(&block.bytes);
    exec.finalize();
    // SAFETY: offset 0 is the block entry. The block's link pools still hold
    // the compiler's runtime-exit values, `cpu.jit_link_budget` is 0, and
    // `mem` is the type the block was compiled for.
    let entry: extern "C" fn(*mut Cpu64, *mut M) -> u64 = unsafe { exec.as_fn() };
    cpu.pc = CODE_PC;
    entry(cpu, mem)
}

fn contig(region_len: usize, perm: Perm) -> ContigArena {
    let mut arena = ContigArena::new(DATA, 0x4000);
    arena.map(DATA, region_len, perm).unwrap();
    arena
}

fn trap(cpu: &mut Cpu64) -> Trap {
    cpu.take_pending_trap().expect("STOP_FAULT carries a trap")
}

/// Regression (AArch64): the inline `ContigArena` check tested only the
/// first byte, so an aligned 8-byte store whose last bytes lie past the
/// writable window wrote beyond it. It must take the helper and fault.
#[test]
fn wide_access_ending_past_the_window_takes_the_helper() {
    // The RW window is 0xffc bytes: an aligned `sd` at its last 8-aligned
    // offset ends 4 bytes past it.
    let addr = DATA + 0xff8;
    for terminator in [ECALL, BEQ_ALWAYS_8] {
        let mut arena = contig(0xffc, Perm::RW);
        let mut cpu = Cpu64::new();
        cpu.xregs[10] = addr;
        cpu.xregs[5] = 0x1122_3344_5566_7788;
        let stop = run(&[sd(5, 10, 0), terminator], BackendKind::ContigArena, &mut cpu, &mut arena);
        assert_eq!(stop, STOP_FAULT);
        assert_eq!(trap(&mut cpu), Trap::StoreFault { pc: CODE_PC, addr });
        assert_eq!(arena.read_bytes_unchecked(addr, 8).unwrap(), &[0u8; 8]);
        assert_eq!(arena.read_bytes_unchecked(DATA + 0x1000, 8).unwrap(), &[0u8; 8]);

        let mut cpu = Cpu64::new();
        cpu.xregs[10] = addr;
        let stop = run(&[ld(6, 10, 0), terminator], BackendKind::ContigArena, &mut cpu, &mut arena);
        assert_eq!(stop, STOP_FAULT);
        assert_eq!(trap(&mut cpu), Trap::LoadFault { pc: CODE_PC, addr });
    }
}

/// Regression: inline fast paths performed misaligned accesses that the
/// interpreter rejects. They must reach the helper and trap.
#[test]
fn misaligned_access_inside_the_window_traps_like_the_interpreter() {
    let addr = DATA + 0x102;
    for terminator in [ECALL, BEQ_ALWAYS_8] {
        let mut arena = contig(0x1000, Perm::RW);
        let mut cpu = Cpu64::new();
        cpu.xregs[10] = addr;
        let stop = run(&[lw(6, 10, 0), terminator], BackendKind::ContigArena, &mut cpu, &mut arena);
        assert_eq!(stop, STOP_FAULT);
        assert_eq!(trap(&mut cpu), Trap::MisalignedLoad { pc: CODE_PC, addr });

        let mut cpu = Cpu64::new();
        cpu.xregs[10] = addr;
        cpu.xregs[5] = u64::MAX;
        let stop = run(&[sw(5, 10, 0), terminator], BackendKind::ContigArena, &mut cpu, &mut arena);
        assert_eq!(stop, STOP_FAULT);
        assert_eq!(trap(&mut cpu), Trap::MisalignedStore { pc: CODE_PC, addr });
        assert_eq!(arena.read_bytes_unchecked(addr, 4).unwrap(), &[0u8; 4]);
    }
}

/// Same as above for `SparsePages`. The first, aligned access fills the
/// page cache, so the misaligned access after it reaches the inline path.
#[test]
fn misaligned_sparse_access_after_a_cache_fill_traps() {
    let mut pages = SparsePages::new();
    pages.map(DATA, 0x1000, Perm::RW).unwrap();
    let mut cpu = Cpu64::new();
    cpu.xregs[10] = DATA;
    let code = [ld(6, 10, 0), sd(6, 10, 8), lw(7, 10, 2), ECALL];
    let stop = run(&code, BackendKind::SparsePages, &mut cpu, &mut pages);
    assert_eq!(stop, STOP_FAULT);
    assert_eq!(trap(&mut cpu), Trap::MisalignedLoad { pc: CODE_PC + 8, addr: DATA + 2 });

    let mut cpu = Cpu64::new();
    cpu.xregs[10] = DATA;
    let code = [ld(6, 10, 0), sd(6, 10, 8), sw(6, 10, 6), ECALL];
    let stop = run(&code, BackendKind::SparsePages, &mut cpu, &mut pages);
    assert_eq!(stop, STOP_FAULT);
    assert_eq!(trap(&mut cpu), Trap::MisalignedStore { pc: CODE_PC + 8, addr: DATA + 6 });
}

/// Lower, optimize, and compile `code` through the AArch64 IR backend
/// (forcing the path the block-level compiler may skip), run it, and return
/// the stop code.
#[cfg(target_arch = "aarch64")]
fn run_ir(code: &[u32], terminator: risky_jit::lower::TerminatorSpec, cpu: &mut Cpu64, mem: &mut ContigArena) -> u64 {
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let region = PredecodedRegion::from_bytes(CODE_PC, &bytes);
    let mut predecoded = Predecoded::new();
    predecoded.push_region(region);
    let body: Vec<_> = (0..code.len() as u64)
        .map(|i| {
            let pc = CODE_PC + 4 * i;
            (pc, predecoded.slot(pc).unwrap().instr, 4)
        })
        .collect();
    let end_pc = CODE_PC + 4 * code.len() as u64 + 4;
    let count = code.len() as u32 + 1;
    let mut block = risky_jit::lower::lower_to_ir(CODE_PC, end_pc, &body, terminator, count)
        .expect("body lowers");
    risky_jit::cse::run(&mut block);
    risky_jit::dce::run(&mut block);
    let compiled = risky_jit::codegen::compile_ir_for(&block, BackendKind::ContigArena)
        .expect("IR backend compiles the block");
    let mut exec = ExecMem::alloc(compiled.bytes.len()).unwrap();
    exec.write(&compiled.bytes);
    exec.finalize();
    // SAFETY: as in `run`.
    let entry: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { exec.as_fn() };
    cpu.pc = CODE_PC;
    entry(cpu, mem)
}

/// Regression (AArch64 IR path): store-to-load forwarding returned the
/// stored register unchanged instead of the load's extension of its low
/// bytes.
#[test]
fn forwarded_narrow_loads_see_only_the_stored_bytes() {
    let cases = [
        (sw(5, 10, 0), lw(6, 10, 0), 0x1_0000_0001u64, 1u64),
        (sw(5, 10, 0), i_type(0x03, 6, 6, 10, 0), 0x1_8000_0000, 0x8000_0000), // lwu
        (sb(5, 10, 0), lbu(6, 10, 0), 0x1ff, 0xff),
    ];
    for (store, load, stored, expected) in cases {
        for terminator in [ECALL, BEQ_ALWAYS_8] {
            let mut arena = contig(0x1000, Perm::RW);
            let mut cpu = Cpu64::new();
            cpu.xregs[10] = DATA;
            cpu.xregs[5] = stored;
            let stop = run(&[store, load, terminator], BackendKind::ContigArena, &mut cpu, &mut arena);
            assert_ne!(stop, STOP_FAULT);
            assert_eq!(cpu.xregs[6], expected, "block path, stored {stored:#x}");
        }
        #[cfg(target_arch = "aarch64")]
        {
            let mut arena = contig(0x1000, Perm::RW);
            let mut cpu = Cpu64::new();
            cpu.xregs[10] = DATA;
            cpu.xregs[5] = stored;
            let jump = risky_jit::lower::TerminatorSpec::Jump { target_pc: 0x2000, link_reg: 0, link_pc: 0 };
            let stop = run_ir(&[store, load], jump, &mut cpu, &mut arena);
            assert_eq!(stop, STOP_NEXT_BLOCK);
            assert_eq!(cpu.xregs[6], expected, "IR path, stored {stored:#x}");
        }
    }
}

/// Regression (AArch64): the W-form divide-by-zero test compared all 64
/// bits of the divisor, so a divisor with zero low 32 bits and non-zero
/// upper bits produced 0 instead of -1.
#[cfg(target_arch = "aarch64")]
#[test]
fn w_form_division_uses_only_the_low_32_bits_of_the_operands() {
    for terminator in [ECALL, BEQ_ALWAYS_8] {
        let mut arena = contig(0x1000, Perm::RW);
        let mut cpu = Cpu64::new();
        cpu.xregs[5] = 7;
        cpu.xregs[6] = 0x1_0000_0000; // low word 0
        cpu.xregs[11] = 0x5_8000_0000; // low word INT32_MIN
        cpu.xregs[12] = 0x3_ffff_ffff; // low word -1
        let code = [
            divw(7, 5, 6),
            divuw(8, 5, 6),
            remw(9, 5, 6),
            remuw(13, 5, 6),
            divw(14, 11, 12),
            remw(15, 11, 12),
            terminator,
        ];
        run(&code, BackendKind::ContigArena, &mut cpu, &mut arena);
        assert_eq!(cpu.xregs[7], u64::MAX, "divw by a zero low word");
        assert_eq!(cpu.xregs[8], u64::MAX, "divuw by a zero low word");
        assert_eq!(cpu.xregs[9], 7, "remw by a zero low word");
        assert_eq!(cpu.xregs[13], 7, "remuw by a zero low word");
        assert_eq!(cpu.xregs[14], 0xffff_ffff_8000_0000, "INT32_MIN / -1");
        assert_eq!(cpu.xregs[15], 0, "INT32_MIN % -1");
    }
}

/// Regression: `rdinstret` inside a block returned the count at block entry
/// because blocks add their retired count only at exits.
#[test]
fn rdinstret_inside_a_block_counts_earlier_instructions() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    cpu.instret = 100;
    let code = [addi(5, 5, 1), addi(5, 5, 1), addi(5, 5, 1), rdinstret(6), ECALL];
    let stop = run(&code, BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_UNSUPPORTED);
    assert_eq!(cpu.xregs[6], 103);
    assert_eq!(cpu.instret, 104);
}

/// Regression (AArch64): a faulting AMO did not add the instructions retired
/// before it to `cpu.instret`.
#[test]
fn faulting_amo_reports_the_instructions_retired_before_it() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    cpu.xregs[10] = DATA + 0x2000; // unmapped
    let code = [addi(5, 5, 1), addi(5, 5, 1), amoadd_w(6, 7, 10), ECALL];
    let stop = run(&code, BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_FAULT);
    assert_eq!(cpu.instret, 2);
    assert_eq!(cpu.xregs[5], 2);
    assert!(matches!(trap(&mut cpu), Trap::LoadFault { pc, .. } if pc == CODE_PC + 8));
}

/// A store completed by a helper clears an overlapping reservation, so the
/// following `sc.w` fails as in the interpreter. The data lives in the
/// smaller of two RW regions, outside the `ContigArena` inline window, so
/// the store goes through the helper.
#[test]
fn helper_store_between_lr_and_sc_makes_sc_fail() {
    let mut arena = ContigArena::new(DATA, 0x4000);
    arena.map(DATA, 0x2000, Perm::RW).unwrap(); // inline window
    let small = DATA + 0x3000;
    arena.map(small, 0x100, Perm::RW).unwrap();
    for backend_mem in 0..2 {
        let mut cpu = Cpu64::new();
        cpu.xregs[10] = small;
        cpu.xregs[7] = 5;
        let code = [lr_w(6, 10), sw(7, 10, 0), sc_w(8, 7, 10), ECALL];
        let stop = if backend_mem == 0 {
            run(&code, BackendKind::ContigArena, &mut cpu, &mut arena)
        } else {
            let mut pages = SparsePages::new();
            pages.map(small, 0x1000, Perm::RW).unwrap();
            run(&code, BackendKind::SparsePages, &mut cpu, &mut pages)
        };
        assert_eq!(stop, STOP_UNSUPPORTED);
        assert_eq!(cpu.xregs[8], 1, "sc.w after an intervening store must fail");
        assert_eq!(cpu.reservation, None);
    }
}

/// A faulting `sc.w` keeps the reservation, as in the interpreter.
#[test]
fn faulting_sc_keeps_the_reservation() {
    let mut arena = contig(0x1000, Perm::R);
    let mut cpu = Cpu64::new();
    cpu.xregs[10] = DATA;
    let code = [lr_w(6, 10), sc_w(8, 7, 10), ECALL];
    let stop = run(&code, BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_FAULT);
    assert_eq!(trap(&mut cpu), Trap::StoreFault { pc: CODE_PC + 4, addr: DATA });
    assert_eq!(cpu.reservation, Some(Reservation { addr: DATA, size: 4 }));
}

/// Taken branches still leave through the runtime exit when the link budget
/// is zero; used above to reach the IR path.
#[test]
fn branch_terminated_block_returns_next_block() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    let stop = run(&[addi(5, 0, 3), BEQ_ALWAYS_8], BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_NEXT_BLOCK);
    assert_eq!(cpu.pc, CODE_PC + 4 + 8);
    assert_eq!(cpu.xregs[5], 3);
}

/// Regression (AArch64): when the block compiler inlined the target of a
/// `jal x0` (`j`), the jump was dropped from the per-op retire counts, so a
/// block ending in a branch under-counted `cpu.instret` by one per inlined
/// jump. x86-64 ends the block at the `j` instead.
#[test]
fn inlined_plain_jump_still_counts_as_retired() {
    // 0x1000 addi     x5, x5, 1
    // 0x1004 j        0x100c
    // 0x1008 (skipped)
    // 0x100c rdinstret x5          (outside the IR subset: direct emitter)
    // 0x1010 beq      x0, x0, 0x1018
    const J_PLUS_8: u32 = 0x0080_006f;
    let code = [addi(5, 5, 1), J_PLUS_8, addi(5, 5, 100), rdinstret(5), BEQ_ALWAYS_8];
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    let stop = run(&code, BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_NEXT_BLOCK);
    if cpu.pc == CODE_PC + 0xc {
        // Block ended at the jump.
        assert_eq!((cpu.instret, cpu.xregs[5]), (2, 1));
    } else {
        assert_eq!(cpu.pc, CODE_PC + 0x18);
        assert_eq!(cpu.instret, 4);
        assert_eq!(cpu.xregs[5], 2, "rdinstret after addi and j");
    }
}

/// Regression: an inline (fast-path) store between `lr.w` and `sc.w` did not
/// clear the reservation, so the `sc.w` succeeded where the interpreter fails
/// it. The data is inside the `ContigArena` inline window, and for
/// `SparsePages` on the page that `lr.w` just loaded into the page cache.
#[test]
fn inline_store_between_lr_and_sc_makes_sc_fail() {
    let code = [lr_w(6, 10), sw(7, 10, 0), sc_w(8, 7, 10), ECALL];
    for sparse in [false, true] {
        let mut cpu = Cpu64::new();
        cpu.xregs[10] = DATA + 0x40;
        cpu.xregs[7] = 5;
        let stop = if sparse {
            let mut pages = SparsePages::new();
            pages.map(DATA, 0x1000, Perm::RW).unwrap();
            run(&code, BackendKind::SparsePages, &mut cpu, &mut pages)
        } else {
            let mut arena = contig(0x1000, Perm::RW);
            run(&code, BackendKind::ContigArena, &mut cpu, &mut arena)
        };
        assert_eq!(stop, STOP_UNSUPPORTED);
        assert_eq!(cpu.xregs[8], 1, "sc.w after an inline store must fail (sparse={sparse})");
        assert_eq!(cpu.reservation, None);
    }
}

/// A reservation set outside native code (here as the interpreter would)
/// also sends an overlapping inline store to the helper.
#[test]
fn inline_store_clears_a_reservation_made_before_the_block() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    cpu.set_reservation(Reservation { addr: DATA + 0x80, size: 8 });
    cpu.xregs[10] = DATA + 0x80;
    let stop = run(&[sb(7, 10, 3), sc_w(8, 7, 10), ECALL], BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_UNSUPPORTED);
    assert_eq!(cpu.xregs[8], 1);
    assert_eq!(cpu.reservation, None);
}

/// The inline check is per 8-byte granule; the helper then applies the exact
/// overlap rule, so a store next to (not over) a 4-byte reservation keeps it
/// and the `sc.w` succeeds.
#[test]
fn store_beside_a_word_reservation_keeps_it() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    cpu.xregs[10] = DATA + 0x44;
    cpu.xregs[11] = DATA + 0x40;
    cpu.xregs[7] = 9;
    let code = [lr_w(6, 10), sw(7, 11, 0), sc_w(8, 7, 10), ECALL];
    let stop = run(&code, BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_UNSUPPORTED);
    assert_eq!(cpu.xregs[8], 0, "non-overlapping store must not break the reservation");
    assert_eq!(arena.read_bytes_unchecked(DATA + 0x44, 4).unwrap(), &9u32.to_le_bytes());
}

#[cfg(target_arch = "aarch64")]
fn mulhsu(rd: u32, rs1: u32, rs2: u32) -> u32 { r_type(0x33, 2, 1, rd, rs1, rs2) }
fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 { i_type(0x67, 0, rd, rs1, imm) }
/// OP-FP with `rm = rne`: `funct7` selects the operation and precision.
#[cfg(target_arch = "aarch64")]
fn fp_op(f7: u32, rd: u32, rs1: u32, rs2: u32) -> u32 { r_type(0x53, 0, f7, rd, rs1, rs2) }

/// The value the test puts in register `reg`: `a` in x10, `b` in x11.
#[cfg(target_arch = "aarch64")]
fn cpu_input(a: u64, b: u64, reg: u32) -> u64 {
    if reg == 10 { a } else { b }
}

/// Reference `mulhsu`: high 64 bits of signed `a` times unsigned `b`.
#[cfg(target_arch = "aarch64")]
fn mulhsu_ref(a: u64, b: u64) -> u64 {
    ((i128::from(a as i64) * i128::from(b)) >> 64) as u64
}

/// Regression (AArch64): `mulhsu` wrote its destination before computing the
/// sign correction from its operands, so `rd == rs1` or `rd == rs2` produced
/// the unsigned high product instead. The x86-64 JIT leaves `mulhsu` to the
/// interpreter.
#[cfg(target_arch = "aarch64")]
#[test]
fn mulhsu_with_the_destination_equal_to_a_source() {
    let (a, b) = ((-0xb504_f332i64) as u64, 5u64);
    // (10, 10, 10) is riscv-arch-test's `mulhsu x29, x29, x29` case, where
    // both operands are the destination's (negative) value.
    for (rd, rs1, rs2) in [(10, 10, 11), (11, 10, 11), (12, 10, 11), (10, 10, 10)] {
        for terminator in [ECALL, BEQ_ALWAYS_8] {
            let mut arena = contig(0x1000, Perm::RW);
            let mut cpu = Cpu64::new();
            cpu.xregs[10] = a;
            cpu.xregs[11] = b;
            run(&[mulhsu(rd, rs1, rs2), terminator], BackendKind::ContigArena, &mut cpu, &mut arena);
            let expected = mulhsu_ref(cpu_input(a, b, rs1), cpu_input(a, b, rs2));
            assert_eq!(cpu.xregs[rd as usize], expected, "block path, mulhsu x{rd}, x{rs1}, x{rs2}");
        }
        {
            let mut arena = contig(0x1000, Perm::RW);
            let mut cpu = Cpu64::new();
            cpu.xregs[10] = a;
            cpu.xregs[11] = b;
            let jump = risky_jit::lower::TerminatorSpec::Jump { target_pc: 0x2000, link_reg: 0, link_pc: 0 };
            run_ir(&[mulhsu(rd, rs1, rs2)], jump, &mut cpu, &mut arena);
            let expected = mulhsu_ref(cpu_input(a, b, rs1), cpu_input(a, b, rs2));
            assert_eq!(cpu.xregs[rd as usize], expected, "IR path, mulhsu x{rd}, x{rs1}, x{rs2}");
        }
    }
}

/// Regression (AArch64): `jalr` did not clear bit 0 of its target, so a
/// target with bit 0 set made the next fetch fault.
#[test]
fn jalr_clears_bit_0_of_the_target() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    cpu.xregs[5] = 0x2000;
    let stop = run(&[jalr(1, 5, 1)], BackendKind::ContigArena, &mut cpu, &mut arena);
    assert_ne!(stop, STOP_FAULT);
    assert_eq!(cpu.pc, 0x2000);
    assert_eq!(cpu.xregs[1], CODE_PC + 4, "link register");
}

/// Regression (AArch64): native floating-point arithmetic propagated NaN
/// payloads and skipped the NaN-box check, where RISC-V returns the
/// canonical NaN. The x86-64 JIT leaves floating point to the interpreter.
#[cfg(target_arch = "aarch64")]
#[test]
fn fp_arithmetic_returns_the_canonical_nan() {
    const SINGLE_NAN: u64 = 0xffff_ffff_7fc0_0000;
    const DOUBLE_NAN: u64 = 0x7ff8_0000_0000_0000;
    let single_one = 0xffff_ffff_3f80_0000;
    let cases = [
        // (funct7, rs1 bits, rs2 bits, expected rd bits)
        (0x00, 0xffff_ffff_7fc0_0001, single_one, SINGLE_NAN), // fadd.s, NaN with payload
        (0x08, single_one, 0xffff_ffff_ffc5_5555, SINGLE_NAN), // fmul.s, negative NaN with payload
        (0x0c, 0x0000_0000_3f80_0000, single_one, SINGLE_NAN), // fdiv.s, operand not NaN-boxed
        (0x2c, 0xffff_ffff_7fc0_0001, 0, SINGLE_NAN),          // fsqrt.s
        (0x01, 0x7ff8_0000_0000_0001, 0x3ff0_0000_0000_0000, DOUBLE_NAN), // fadd.d
        (0x0d, 0, 0, DOUBLE_NAN),                              // fdiv.d 0/0
        (0x2d, 0xfff8_0000_0000_0001, 0, DOUBLE_NAN),          // fsqrt.d
    ];
    for (f7, a, b, expected) in cases {
        let mut arena = contig(0x1000, Perm::RW);
        let mut cpu = Cpu64::new();
        cpu.fregs[1] = a;
        cpu.fregs[2] = b;
        // FSQRT encodes rs2 = 0; the other operations read f2.
        let rs2 = if f7 & 0x7c == 0x2c { 0 } else { 2 };
        run(&[fp_op(f7, 3, 1, rs2), ECALL], BackendKind::ContigArena, &mut cpu, &mut arena);
        assert_eq!(cpu.fregs[3], expected, "funct7 {f7:#x} on {a:#018x}, {b:#018x}");
    }
}

/// A load that faults in an IR block keeps the register writes of the
/// instructions before it, as the interpreter does.
#[cfg(target_arch = "aarch64")]
#[test]
fn ir_block_fault_keeps_earlier_register_writes() {
    let mut arena = contig(0x1000, Perm::RW);
    let mut cpu = Cpu64::new();
    cpu.xregs[5] = 41;
    cpu.xregs[7] = 0x10; // unmapped
    let jump = risky_jit::lower::TerminatorSpec::Jump { target_pc: 0x2000, link_reg: 0, link_pc: 0 };
    let stop = run_ir(&[addi(5, 5, 1), lw(6, 7, 0)], jump, &mut cpu, &mut arena);
    assert_eq!(stop, STOP_FAULT);
    assert!(matches!(trap(&mut cpu), Trap::LoadFault { pc, addr: 0x10 } if pc == CODE_PC + 4));
    assert_eq!(cpu.instret, 1);
    assert_eq!(cpu.xregs[5], 42, "the addi before the faulting load retired");
}
