use risky_core::rvc::decompress;
use risky_core::{Cpu64, GuestMemory, Instr, Perm, decode, step};
use risky_memory::ContigArena;

#[test]
fn c_lw_does_not_clobber_s2_before_following_ld() {
    // This exact pair occurs in CPython 3.12's computed-goto build at
    // _PyObject_MakeTpCall+0x56:
    //   c.lw a4, 36(s0)
    //   ld   a5, 0(s2)
    assert_eq!(
        decode(decompress(0x5058)),
        Instr::Lw {
            rd: 14,
            rs1: 8,
            imm: 36,
        }
    );
    assert_eq!(
        decode(0x0009_3783),
        Instr::Ld {
            rd: 15,
            rs1: 18,
            imm: 0,
        }
    );

    let mut mem = ContigArena::new(0x1000, 0x1000);
    mem.map(0x1000, 0x1000, Perm::RWX).unwrap();
    mem.write_u16(0x1000, 0x5058).unwrap();
    mem.write_u16(0x1002, 0x3783).unwrap();
    mem.write_u16(0x1004, 0x0009).unwrap();
    mem.write_u32(0x1100, 0xfeed_beef).unwrap();
    mem.write_u64(0x1180, 0x0123_4567_89ab_cdef).unwrap();

    let mut cpu = Cpu64::new();
    cpu.pc = 0x1000;
    cpu.set_x(8, 0x1100 - 36);
    cpu.set_x(18, 0x1180);

    assert!(matches!(
        step(&mut cpu, &mut mem),
        risky_core::StepOutcome::Ok
    ));
    assert_eq!(cpu.x(14), 0xffff_ffff_feed_beef);
    assert_eq!(cpu.x(18), 0x1180);
    assert_eq!(cpu.pc, 0x1002);

    assert!(matches!(
        step(&mut cpu, &mut mem),
        risky_core::StepOutcome::Ok
    ));
    assert_eq!(cpu.x(15), 0x0123_4567_89ab_cdef);
    assert_eq!(cpu.x(18), 0x1180);
    assert_eq!(cpu.pc, 0x1006);
}
