//! Fused predecoded slots must leave the same architectural state as
//! executing the original instruction pair one at a time.

use risky_core::{Cpu64, Instr, Predecoded, PredecodedRegion, StepOutcome, step, step_fast};
use risky_memory::{ContigArena, Perm};

const BASE: u64 = 0x1000;

fn image(words: &[u32]) -> (ContigArena, Predecoded) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut mem = ContigArena::new(0, 0x10000);
    mem.map(BASE, 0x1000, Perm::RX).unwrap();
    mem.write_bytes_unchecked(BASE, &bytes).unwrap();
    let mut pre = Predecoded::new();
    pre.push_region(PredecodedRegion::from_bytes(BASE, &bytes));
    (mem, pre)
}

/// A hart with a recognizable non-zero value in every register, so a missed
/// register write shows up as a difference.
fn seeded_cpu() -> Cpu64 {
    let mut cpu = Cpu64::new();
    for i in 1..32 {
        cpu.set_x(i, 0x1111_0000_0000_0000 | u64::from(i));
    }
    cpu.pc = BASE;
    cpu
}

/// Run the two-instruction pair with `step` (two steps) and with `step_fast`
/// (one step if fused, two otherwise) and require identical state.
fn assert_pair_matches_reference(words: [u32; 2]) -> Instr {
    let (mut mem, pre) = image(&words);
    let first_slot = pre.slot(BASE).unwrap().instr;

    let mut reference = seeded_cpu();
    while reference.instret < 2 {
        assert!(matches!(step(&mut reference, &mut mem), StepOutcome::Ok));
    }
    let mut fast = seeded_cpu();
    while fast.instret < 2 {
        assert!(matches!(step_fast(&mut fast, &mut mem, &pre), StepOutcome::Ok));
    }
    assert_eq!(fast.xregs, reference.xregs, "registers for {words:08x?} ({first_slot:?})");
    assert_eq!(fast.pc, reference.pc, "pc for {words:08x?} ({first_slot:?})");
    first_slot
}

// x1 = ra, x6 = t1.
const AUIPC_T1_1: u32 = 0x0000_1317; // auipc t1, 0x1
const JALR_X0_T1_16: u32 = 0x0103_0067; // jalr x0, 16(t1)
const JALR_RA_T1_16: u32 = 0x0103_00e7; // jalr ra, 16(t1)
const AUIPC_RA_1: u32 = 0x0000_1097; // auipc ra, 0x1
const JALR_RA_RA_16: u32 = 0x0100_80e7; // jalr ra, 16(ra)

#[test]
fn tail_form_auipc_jalr_is_not_fused_and_keeps_auipc_write() {
    // `tail` form: the AUIPC target register differs from the link register.
    let slot = assert_pair_matches_reference([AUIPC_T1_1, JALR_X0_T1_16]);
    assert!(matches!(slot, Instr::Auipc { rd: 6, .. }), "{slot:?}");
    // Link register differs from the AUIPC target, but is not x0.
    let slot = assert_pair_matches_reference([AUIPC_T1_1, JALR_RA_T1_16]);
    assert!(matches!(slot, Instr::Auipc { rd: 6, .. }), "{slot:?}");
}

#[test]
fn call_form_auipc_jalr_is_fused_and_matches_reference() {
    let slot = assert_pair_matches_reference([AUIPC_RA_1, JALR_RA_RA_16]);
    assert_eq!(slot, Instr::FusedAuipcJalr { rd: 1, imm: 0x1010 });
}

#[test]
fn other_fused_pairs_match_reference() {
    // auipc a0, 0x1 ; addi a0, a0, 16
    let slot = assert_pair_matches_reference([0x0000_1517, 0x0105_0513]);
    assert_eq!(slot, Instr::FusedAuipcAddi { rd: 10, imm: 0x1010 });
    // lui a0, 0x12345 ; addi a0, a0, 0x678
    let slot = assert_pair_matches_reference([0x1234_5537, 0x6785_0513]);
    assert_eq!(slot, Instr::FusedLuiAddi { rd: 10, imm: 0x1234_5678 });
    // slli a0, a1, 32 ; srli a0, a0, 32
    let slot = assert_pair_matches_reference([0x0205_9513, 0x0205_5513]);
    assert_eq!(slot, Instr::FusedZext32 { rd: 10, rs1: 11 });
    // slli a0, a1, 32 ; srai a0, a0, 32
    let slot = assert_pair_matches_reference([0x0205_9513, 0x4205_5513]);
    assert_eq!(slot, Instr::FusedSext32 { rd: 10, rs1: 11 });
}
