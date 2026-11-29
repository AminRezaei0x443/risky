//! End-to-end checks of `risky run` exit statuses and `--mem` stack placement.

use std::process::Command;

/// A static RV64 ELF whose entry runs `li a0, <code>; li a7, 93; ecall`.
fn exit_elf(code: i16) -> Vec<u8> {
    assert!((-2048..2048).contains(&code), "addi immediate");
    let addi_a0 = ((code as u32 & 0xfff) << 20) | (10 << 7) | 0x13;
    let words = [addi_a0, 0x05d0_0893, 0x0000_0073];
    let text: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    const ENTRY: u64 = 0x10000;
    let off = 0x1000usize;
    let mut o = vec![0u8; off + text.len()];
    o[0..4].copy_from_slice(b"\x7fELF");
    o[4] = 2;
    o[5] = 1;
    o[6] = 1;
    let w16 = |o: &mut [u8], p: usize, v: u16| o[p..p + 2].copy_from_slice(&v.to_le_bytes());
    let w32 = |o: &mut [u8], p: usize, v: u32| o[p..p + 4].copy_from_slice(&v.to_le_bytes());
    let w64 = |o: &mut [u8], p: usize, v: u64| o[p..p + 8].copy_from_slice(&v.to_le_bytes());
    w16(&mut o, 0x10, 2);
    w16(&mut o, 0x12, 243);
    w32(&mut o, 0x14, 1);
    w64(&mut o, 0x18, ENTRY);
    w64(&mut o, 0x20, 0x40);
    w16(&mut o, 0x34, 64);
    w16(&mut o, 0x36, 56);
    w16(&mut o, 0x38, 1);
    w32(&mut o, 0x40, 1);
    w32(&mut o, 0x44, 5);
    w64(&mut o, 0x48, off as u64);
    w64(&mut o, 0x50, ENTRY);
    w64(&mut o, 0x58, ENTRY);
    w64(&mut o, 0x60, text.len() as u64);
    w64(&mut o, 0x68, text.len() as u64);
    w64(&mut o, 0x70, 0x1000);
    o[off..].copy_from_slice(&text);
    o
}

fn run_exit(code: i16, extra: &[&str]) -> Option<i32> {
    let path = std::env::temp_dir().join(format!("risky-cli-exit-{}-{code}-{}.elf", std::process::id(), extra.len()));
    std::fs::write(&path, exit_elf(code)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_risky"))
        .arg("run")
        .arg(&path)
        .args(extra)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    out.status.code()
}

#[test]
fn guest_exit_codes_map_like_linux() {
    assert_eq!(run_exit(0, &[]), Some(0));
    assert_eq!(run_exit(3, &[]), Some(3));
    assert_eq!(run_exit(-1, &[]), Some(255));
    // Previously any code outside 0..=255 exited 0; 256 & 0xff == 0 must not
    // report success either.
    assert_eq!(run_exit(256, &[]), Some(1));
    assert_eq!(run_exit(-2048, &[]), Some(1));
}

#[test]
fn small_mem_moves_the_stack_into_the_window() {
    // Previously `--mem 16M` failed with StackOutOfRange (stack stayed at 64 MiB).
    assert_eq!(run_exit(7, &["--mem", "16M"]), Some(7));
    assert_eq!(run_exit(7, &["--mem", "1M", "--mem-base", "0"]), Some(7));
    assert_eq!(run_exit(7, &["--mem", "16M", "--stack-top", "0x8000000"]), Some(2), "stack above the window");
}
