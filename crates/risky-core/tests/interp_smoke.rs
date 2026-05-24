//! End-to-end smoke tests for the reference interpreter, using ContigArena.

use risky_core::{Cpu64, StepOutcome, Trap, step};
use risky_memory::{ContigArena, Perm};

/// Lay down a small program at `base`, set PC, and step until trap or limit.
fn run(prog: &[u32], base: u64, max_steps: usize) -> (Cpu64, Option<Trap>) {
    let mut mem = ContigArena::new(0, 0x100000);
    let prog_bytes: Vec<u8> = prog.iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
    let prog_size = prog_bytes.len().next_multiple_of(0x1000).max(0x1000);
    mem.map(base, prog_size, Perm::RX).unwrap();
    mem.write_bytes_unchecked(base, &prog_bytes).unwrap();

    let mut cpu = Cpu64::new();
    cpu.pc = base;
    for _ in 0..max_steps {
        match step(&mut cpu, &mut mem) {
            StepOutcome::Ok => continue,
            StepOutcome::Trapped(t) => return (cpu, Some(t)),
        }
    }
    (cpu, None)
}

#[test]
fn addi_then_ecall() {
    // addi x1, x0, 42    ; x1 = 42
    // addi x2, x1, 8     ; x2 = 50
    // ecall              ; trap to host
    let prog = [
        0x02a00093, // addi x1, x0, 42
        0x00808113, // addi x2, x1, 8
        0x00000073, // ecall
    ];
    let (cpu, trap) = run(&prog, 0x10000, 100);
    assert_eq!(cpu.x(1), 42);
    assert_eq!(cpu.x(2), 50);
    assert!(matches!(trap, Some(Trap::EnvCall { .. })));
}

#[test]
fn branch_taken() {
    // addi x1, x0, 5
    // addi x2, x0, 5
    // beq  x1, x2, +8     ; skip the next ECALL
    // ecall               ; should NOT execute
    // ebreak              ; lands here
    let prog = [
        0x00500093, // addi x1, x0, 5
        0x00500113, // addi x2, x0, 5
        0x00208463, // beq x1, x2, +8
        0x00000073, // ecall
        0x00100073, // ebreak
    ];
    let (_cpu, trap) = run(&prog, 0x10000, 100);
    assert!(matches!(trap, Some(Trap::Breakpoint { .. })));
}

#[test]
fn lui_and_addi_form_constant() {
    // lui  x1, 0x12345    ; x1 = 0x12345000
    // addi x1, x1, 0x678  ; x1 = 0x12345678
    // ebreak
    let prog = [
        0x123450b7, // lui x1, 0x12345
        0x67808093, // addi x1, x1, 0x678
        0x00100073, // ebreak
    ];
    let (cpu, trap) = run(&prog, 0x10000, 100);
    assert_eq!(cpu.x(1), 0x12345678);
    assert!(matches!(trap, Some(Trap::Breakpoint { .. })));
}

#[test]
fn jal_then_jalr_link() {
    // _start:
    //   jal x1, fn        ; link to ra, jump fn
    //   ebreak            ; reached after return
    // fn:
    //   addi x10, x0, 99
    //   jalr x0, x1, 0    ; return
    let prog = [
        0x008000ef, // jal x1, +8
        0x00100073, // ebreak
        0x06300513, // addi x10, x0, 99
        0x00008067, // jalr x0, x1, 0
    ];
    let (cpu, trap) = run(&prog, 0x10000, 100);
    assert_eq!(cpu.x(10), 99);
    assert!(matches!(trap, Some(Trap::Breakpoint { .. })));
}

#[test]
fn load_store_round_trip() {
    // addi x1, x0, 0x100    ; x1 = data base (mapped RW below)
    // addi x2, x0, -1       ; x2 = 0xffffffffffffffff
    // sd   x2, 0(x1)
    // ld   x3, 0(x1)
    // ebreak
    let prog = [
        0x10000093, // addi x1, x0, 0x100
        0xfff00113, // addi x2, x0, -1
        0x0020b023, // sd x2, 0(x1)
        0x0000b183, // ld x3, 0(x1)
        0x00100073, // ebreak
    ];

    let base = 0x10000;
    let mut mem = ContigArena::new(0, 0x100000);
    mem.map(base, 0x1000, Perm::RX).unwrap();
    // data page mapped separately as RW at 0x0 - 0x1000 (contains 0x100).
    mem.map(0, 0x1000, Perm::RW).unwrap();
    let prog_bytes: Vec<u8> = prog.iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
    mem.write_bytes_unchecked(base, &prog_bytes).unwrap();

    let mut cpu = Cpu64::new();
    cpu.pc = base;
    for _ in 0..100 {
        if let StepOutcome::Trapped(t) = step(&mut cpu, &mut mem) {
            assert!(matches!(t, Trap::Breakpoint { .. }));
            break;
        }
    }
    assert_eq!(cpu.x(3), 0xffffffffffffffff);
}

#[test]
fn w_ops_sign_extend() {
    // lui  x1, 0x80000     ; x1 = 0xffffffff_80000000 after sign-extend? No — LUI is unsigned 20-bit.
    // Actually LUI loads the constant into bits 31:12 sign-extended to 64 bits.
    // For this test use ADDIW to force a sign-extending word op.
    //
    // addi  x1, x0, -1     ; x1 = 0xffffffffffffffff
    // addiw x2, x1, 1      ; (uint32)-1 + 1 = 0; sign-extended to 0
    // addiw x3, x1, 2      ; 0xffffffff + 2 truncated to 32 = 0x1; sign-ext = 1
    // ebreak
    let prog = [
        0xfff00093,
        0x0010811b,
        0x0020819b,
        0x00100073,
    ];
    let (cpu, _trap) = run(&prog, 0x10000, 100);
    assert_eq!(cpu.x(2), 0);
    assert_eq!(cpu.x(3), 1);
}
