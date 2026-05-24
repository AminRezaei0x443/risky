//! Build a minimal ELF in memory, run it under the runtime, assert outcome.
//! This covers the full M0 stack: ELF parse → load → memory map → fetch →
//! decode → step → ECALL → syscall handler → exit.

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

const EM_RISCV: u16 = 243;
const ET_EXEC: u16 = 2;
const PT_LOAD: u32 = 1;
const PF_R: u32 = 4;
const PF_X: u32 = 1;
const ENTRY: u64 = 0x10000;

/// Build a minimal static ELF64 RISC-V executable whose `.text` is the
/// given instructions, mapped at [`ENTRY`].
fn build_elf(prog: &[u32]) -> Vec<u8> {
    let text: Vec<u8> = prog.iter().flat_map(|w| w.to_le_bytes()).collect();
    let text_file_off: u64 = 0x1000; // page-aligned

    let mut out = vec![0u8; text_file_off as usize + text.len()];

    // ELF header
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EI_VERSION
    // os/abi (7), abiversion (8), pad — leave zero
    write_u16(&mut out, 0x10, ET_EXEC);
    write_u16(&mut out, 0x12, EM_RISCV);
    write_u32(&mut out, 0x14, 1); // e_version
    write_u64(&mut out, 0x18, ENTRY); // e_entry
    write_u64(&mut out, 0x20, 0x40); // e_phoff
    write_u64(&mut out, 0x28, 0); // e_shoff
    write_u32(&mut out, 0x30, 0); // e_flags
    write_u16(&mut out, 0x34, 64); // e_ehsize
    write_u16(&mut out, 0x36, 56); // e_phentsize
    write_u16(&mut out, 0x38, 1); // e_phnum
    write_u16(&mut out, 0x3a, 0); // e_shentsize
    write_u16(&mut out, 0x3c, 0); // e_shnum
    write_u16(&mut out, 0x3e, 0); // e_shstrndx

    // Program header at 0x40
    let ph = 0x40;
    write_u32(&mut out, ph, PT_LOAD);
    write_u32(&mut out, ph + 4, PF_R | PF_X);
    write_u64(&mut out, ph + 8, text_file_off);
    write_u64(&mut out, ph + 0x10, ENTRY); // p_vaddr
    write_u64(&mut out, ph + 0x18, ENTRY); // p_paddr
    write_u64(&mut out, ph + 0x20, text.len() as u64); // p_filesz
    write_u64(&mut out, ph + 0x28, text.len() as u64); // p_memsz
    write_u64(&mut out, ph + 0x30, 0x1000); // p_align

    out[text_file_off as usize..].copy_from_slice(&text);
    out
}

fn write_u16(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}
fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}
fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[test]
fn ecall_exit_42() {
    // addi a7, x0, 93         ; nr = exit
    // addi a0, x0, 42         ; arg = 42
    // ecall                   ; never returns
    let prog = [
        0x05d00893, // addi x17, x0, 93
        0x02a00513, // addi x10, x0, 42
        0x00000073, // ecall
    ];
    let elf = build_elf(&prog);
    let module = Module::from_elf(elf, &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.stack_top = 0x800000; // well inside the arena
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(42)), "got {outcome:?}");
    // Two ADDIs retire; ECALL traps before it can retire.
    assert_eq!(rt.cpu().instret, 2);
}

#[test]
fn loop_then_exit() {
    // addi  a0, x0, 0
    // addi  t0, x0, 10
    // loop:
    //   addi a0, a0, 1
    //   addi t0, t0, -1
    //   bne  t0, x0, loop
    // addi  a7, x0, 93
    // ecall
    let prog = [
        0x00000513, // addi x10, x0, 0
        0x00a00293, // addi x5, x0, 10
        0x00150513, // addi x10, x10, 1
        0xfff28293, // addi x5, x5, -1
        0xfe029ce3, // bne x5, x0, -8
        0x05d00893, // addi x17, x0, 93
        0x00000073, // ecall
    ];
    let elf = build_elf(&prog);
    let module = Module::from_elf(elf, &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.stack_top = 0x800000;
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run();
    // exit code is a0 at ecall — should be 10
    assert!(matches!(outcome, RunOutcome::Exited(10)), "got {outcome:?}");
}

#[test]
fn illegal_instruction_traps() {
    let prog = [
        0xffffffff, // garbage — definitely illegal
    ];
    let elf = build_elf(&prog);
    let module = Module::from_elf(elf, &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.stack_top = 0x800000;
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    match rt.run() {
        RunOutcome::Trapped(risky_runtime::Trap::IllegalInstruction { .. }) => {}
        other => panic!("expected illegal instr, got {other:?}"),
    }
}
