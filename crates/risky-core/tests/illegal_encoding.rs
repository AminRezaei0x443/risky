//! Every entry point reports the same `raw` value for an illegal instruction:
//! the 32-bit word, or a compressed halfword zero-extended.

use risky_core::{
    Cpu64, Predecoded, PredecodedRegion, StepOutcome, Trap, step, step_fast, step_with_instr,
};
use risky_memory::{ContigArena, Perm};

const BASE: u64 = 0x1000;

fn trap_from_each_engine(code: &[u8]) -> [Trap; 3] {
    let mut mem = ContigArena::new(0, 0x10000);
    mem.map(BASE, 0x1000, Perm::RX).unwrap();
    mem.write_bytes_unchecked(BASE, code).unwrap();
    let mut pre = Predecoded::new();
    pre.push_region(PredecodedRegion::from_bytes(BASE, code));
    let trap = |outcome: StepOutcome| match outcome {
        StepOutcome::Trapped(trap) => trap,
        StepOutcome::Ok => panic!("expected a trap"),
    };

    let mut cpu = Cpu64::new();
    cpu.pc = BASE;
    let reference = trap(step(&mut cpu, &mut mem));

    let mut cpu = Cpu64::new();
    cpu.pc = BASE;
    let fast = trap(step_fast(&mut cpu, &mut mem, &pre));

    // The predecoded run loop in risky-runtime calls `step_with_instr` with the
    // slot's instruction directly.
    let slot = *pre.slot(BASE).unwrap();
    let mut cpu = Cpu64::new();
    let direct = trap(step_with_instr(&mut cpu, &mut mem, BASE, slot.instr, u64::from(slot.length)));
    [reference, fast, direct]
}

#[test]
fn illegal_32_bit_word_reports_the_word_from_every_engine() {
    // SYSTEM opcode with funct3 = 0 and rs1 != 0: not ECALL/EBREAK/xRET/WFI.
    // Found by the engine_diff fuzz target.
    let word: u32 = 0xa001_0073;
    let expected = Trap::IllegalInstruction { pc: BASE, raw: word };
    assert_eq!(trap_from_each_engine(&word.to_le_bytes()), [expected.clone(), expected.clone(), expected]);
}

#[test]
fn illegal_compressed_halfword_reports_the_halfword_from_every_engine() {
    for halfword in [
        0b011_0_00101_00000_01u16, // c.lui x5, 0 (reserved)
        0b100_0_00000_00000_10,    // c.jr x0 (reserved)
        0x0000,                    // all-zero halfword (reserved)
    ] {
        let expected = Trap::IllegalInstruction { pc: BASE, raw: u32::from(halfword) };
        assert_eq!(
            trap_from_each_engine(&halfword.to_le_bytes()),
            [expected.clone(), expected.clone(), expected],
            "{halfword:#06x}"
        );
    }
}
